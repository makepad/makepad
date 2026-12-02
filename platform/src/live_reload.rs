use crate::cx::Cx;
use crate::makepad_script::{
    parser::ScriptParser, tokenizer::ScriptTokenizer, ScriptMod, ScriptModKey,
    ScriptValue,
};
use makepad_live_reload_core::{
    normalize_path, normalize_path_string, normalize_relative_path_string,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use {
    crate::thread::SignalToUI,
    makepad_live_reload_core::{
        start_live_reload_watcher, LiveReloadFileChange, LiveReloadLogger, LiveReloadWatchPlan,
        LiveReloadWatcherHandle, WatchRoot,
    },
    makepad_studio_protocol::StudioToApp,
    crate::makepad_network::mpsc::channel,
};

#[derive(Clone, Debug)]
pub(crate) struct PendingLiveChange {
    file_name: String,
    content: String,
    is_preview: bool,
}

/// The last running source for a file while a preview waits for verification.
/// A disk hot reload can already have installed overrides before the first preview.
pub(crate) struct PreviewBaseline {
    text: Option<String>,
    overrides: Vec<(ScriptModKey, Option<String>)>,
}

pub struct CxLiveReloadState {
    pub(crate) pending_files: Vec<PendingLiveChange>,
    pub script_mod_overrides: crate::makepad_script::ScriptModOverrides,
    pub(crate) preview_files: RwLock<HashMap<String, String>>,
    pub(crate) preview_baselines: HashMap<String, PreviewBaseline>,
    /// Set when overrides were dropped outside the file path (a revert, or a
    /// compiler patch of a design's code under `makepad run`), so the next
    /// live edit re-runs the modules as a DSL change.
    pub(crate) overrides_changed: bool,
    /// Set when a compiler patch under `makepad run` changed the code a design builds (a layout,
    /// an item added or removed) but no design's text: the next live edit re-runs the modules
    /// keeping what code set at run time ([`LiveEditTrigger::CodePatch`]).
    pub(crate) code_patched: bool,
    /// Normalized files whose reverted overrides still need a live-edit pass.
    pub(crate) pending_reverts: HashSet<String>,
    /// Counts completed file/override reload passes, including rejected batches.
    pub(crate) live_edit_seq: u64,
    /// Stays set while a reload dispatches LiveEdit and its same-tick ScriptReapply.
    pub(crate) live_edit_active: bool,
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    pub(crate) file_observer: Option<DesktopHotReloadWatcher>,
}

#[derive(Clone, Copy, Debug)]
struct FilePos {
    line: usize,
    column: usize,
}

#[derive(Clone, Debug)]
struct ExtractedScriptMod {
    code: String,
    rust_value_count: usize,
    first_token_line: usize,
    first_token_column: usize,
}

/// One `script_mod!` block found in a Rust source file, as the hot-reload
/// scanner sees it: where its body sits in the file, the normalized code the
/// runtime compiles for it, and where each `#(...)` placeholder is. Hot
/// reload and the design overlay read the same scan, so an edit the overlay
/// makes to a body is an edit hot reload will accept.
#[derive(Clone, Debug)]
pub struct ScriptModBlock {
    /// Byte offset of the first byte inside the `{`.
    pub body_start: usize,
    /// Byte offset of the closing `}` (exclusive end of the body).
    pub body_end: usize,
    /// One-based file line and column of the block's first token.
    pub first_token_line: usize,
    pub first_token_column: usize,
    /// The normalized code, as the runtime would compile it.
    pub code: String,
    /// How many `#(...)` placeholders the body holds.
    pub rust_value_count: usize,
    /// File byte ranges of the `#(...)` placeholders, in order.
    pub placeholders: Vec<std::ops::Range<usize>>,
    /// File byte offset where `code`'s row 0 begins (the start of the first
    /// token's line), so a row and column inside `code` map to the file.
    pub code_start: usize,
    /// Byte ranges of the same placeholders inside `code` (`#(0)`, `#(1)`
    /// ...), the one place `code` and the file differ in length.
    pub placeholder_code_ranges: Vec<std::ops::Range<usize>>,
}

impl ScriptModBlock {
    /// The file byte offset of a byte offset inside `code`.
    pub fn code_to_file_offset(&self, code_offset: usize) -> usize {
        let mut delta: isize = 0;
        for (file_range, code_range) in self.placeholders.iter().zip(&self.placeholder_code_ranges) {
            if code_range.end <= code_offset {
                delta += file_range.len() as isize - code_range.len() as isize;
            } else if code_range.start < code_offset {
                // Inside a placeholder: the placeholder's start.
                return (self.code_start as isize + code_range.start as isize + delta) as usize;
            } else {
                break;
            }
        }
        (self.code_start as isize + code_offset as isize + delta) as usize
    }
}

/// Scan a Rust source file for its `script_mod!` blocks.
pub fn scan_script_mods(file_name: &str, source: &str) -> Result<Vec<ScriptModBlock>, String> {
    scan_script_mod_blocks(file_name, source)
}

#[derive(Clone, Debug)]
struct CompiledScriptModSite {
    key: ScriptModKey,
    file_name: String,
    original_code: String,
    values: Vec<ScriptValue>,
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub(crate) struct DesktopHotReloadWatcher {
    _watcher: LiveReloadWatcherHandle,
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
type HotReloadWatchPlan = LiveReloadWatchPlan;

impl Default for CxLiveReloadState {
    fn default() -> Self {
        Self {
            pending_files: Vec::new(),
            script_mod_overrides: Default::default(),
            preview_files: RwLock::default(),
            preview_baselines: HashMap::new(),
            overrides_changed: false,
            code_patched: false,
            pending_reverts: HashSet::new(),
            live_edit_seq: 0,
            live_edit_active: false,
            #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
            file_observer: None,
        }
    }
}

impl CxLiveReloadState {
    pub fn queue_file_change(&mut self, file_name: String, content: String) {
        self.pending_files
            .push(PendingLiveChange { file_name, content, is_preview: false });
    }
}

/// Result of [`Cx::handle_live_edit`], discriminating *why* a LiveEdit
/// was triggered. Callers use this to decide whether to do the heavyweight
/// follow-up work (shader cache reset, immediate Event::ScriptReapply
/// pass) that's only justified when the DSL itself just changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LiveEditTrigger {
    /// Nothing pending — handler should not fire `Event::LiveEdit`.
    None,
    /// A `script_mod!` block was hot-reloaded from a file change (file
    /// watcher on desktop, or `StudioToApp::LiveChange` over the studio
    /// websocket). The DSL itself changed; widget trees need a full
    /// re-walk and shader caches may be stale.
    FileChange,
    /// A platform caller invoked `cx.request_live_edit()` (e.g. iOS
    /// rotation re-baking `mod.widgets.SAFE_INSET_PAD_*`). The DSL did
    /// NOT change; we just need `script_mod` to re-evaluate so source
    /// expressions referencing changed primitives pick up new values.
    /// Shader code is unchanged, and any follow-up `ScriptReapply`
    /// triggered by the LiveEdit handler can be deferred to the next
    /// event-loop tick to keep each tick light during the animation.
    Manual,
    /// A compiler patch under `makepad run` changed the code the designs build (a layout, an
    /// item added or removed) and no design's text ([`design_rerun`]). The modules run again, a
    /// design re-run's shader caches go as for `FileChange`, and the tree re-applies with
    /// `Apply::Rebake`: what code set at run time (a title the app set) stays.
    CodePatch,
}

/// How a compiler patch under `makepad run` runs the designs again (`std::relax::patched`), if
/// at all. A design's text (a `script_mod` body), a value one may read (a const, a static) or how
/// items are declared (an attribute, a macro): as an edit of the design, `Apply::Reload`, the
/// template's values winning. Only a layout, or an item added or removed: `Apply::Rebake`, the
/// design's text unchanged, so what code set at run time stays (an app's title set from its
/// document went back to its design's default after a layout patch of Button, 11-28). Bodies
/// alone, `script_mod` not among them: none.
#[cfg(relax)]
pub(crate) fn design_rerun(patched: &std::relax::Patched) -> Option<crate::makepad_script::Apply> {
    use crate::makepad_script::Apply;
    let changed = &patched.changed;
    if changed.values || changed.declarations || patched.bodies.iter().any(|item| item == "script_mod") {
        Some(Apply::Reload)
    } else if changed.layouts || changed.items {
        Some(Apply::Rebake)
    } else {
        None
    }
}

impl Cx {
    /// Resolve a designer request against the VM's registered source files before reading disk.
    pub fn preview_source_file(&self, file: &str) -> Result<String, String> {
        let key = normalize_path_string(Path::new(file));
        let vm = self.script_vm.as_ref().ok_or("no script VM")?;
        for i in 0..vm.body_count() {
            let body = vm.body_module_read(i);
            let Some(module) = body.script_mod() else { continue };
            if resolve_matching_script_mod_file(module, &key).is_some() {
                if let Some(path) = Self::resolve_script_mod_path(module) {
                    return Ok(path);
                }
            }
        }
        Err(format!("no registered source file for {file}"))
    }

    pub fn begin_preview_change(&mut self, file: &str) {
        let key = normalize_path_string(Path::new(file));
        if self.script_data.live_reload.preview_baselines.contains_key(&key) { return; }
        let Some(vm) = self.script_vm.as_ref() else { return };
        let mut active = self.script_data.live_reload.script_mod_overrides.snapshot();
        let overrides = collect_compiled_sites_for_file(vm, &key).into_iter().map(|site| {
            let code = active.remove(&site.key);
            (site.key, code)
        }).collect();
        let text = self.active_preview_text(&key);
        self.script_data.live_reload.preview_baselines.insert(key, PreviewBaseline { text, overrides });
    }

    /// The scanner pairs preview blocks with compiled sites in source order.
    /// Edits in an earlier block can move a later one off its original line.
    pub fn preview_block_index(&self, file: &str, key: &ScriptModKey, block_count: usize) -> Option<usize> {
        let sites = collect_compiled_sites_for_file(self.script_vm.as_ref()?, file);
        (sites.len() == block_count)
            .then(|| sites.iter().position(|site| site.key == *key))
            .flatten()
    }

    /// Files in the last reload whose queued text has reached the runtime.
    pub fn previews_to_verify(&self) -> Vec<String> {
        let reload = &self.script_data.live_reload;
        reload.preview_baselines.keys()
            .filter(|key| !reload.pending_files.iter().any(|p| p.is_preview && p.file_name == key.as_str()))
            .cloned().collect()
    }

    pub fn finish_preview_change(&mut self, file: &str, rollback: bool) -> bool {
        let key = normalize_path_string(Path::new(file));
        let Some(previous) = self.script_data.live_reload.preview_baselines.remove(&key) else { return false };
        if rollback {
            self.clear_preview_text(&key);
            if let Some(text) = previous.text { self.install_preview_text(&key, text); }
            let reload = &mut self.script_data.live_reload;
            for (key, code) in previous.overrides {
                match code {
                    Some(code) => reload.script_mod_overrides.insert(&key, &code),
                    None => { reload.script_mod_overrides.remove(&key); }
                }
            }
            reload.overrides_changed = true;
            reload.pending_reverts.insert(key);
        }
        true
    }

    pub fn live_edit_seq(&self) -> u64 {
        self.script_data.live_reload.live_edit_seq
    }

    pub fn has_pending_live_edit_reload(&self) -> bool {
        let reload = &self.script_data.live_reload;
        !reload.pending_files.is_empty() || reload.overrides_changed || reload.code_patched || !reload.pending_reverts.is_empty()
    }

    pub fn preview_change_queued(&self, file: Option<&str>) -> bool {
        let reload = &self.script_data.live_reload;
        if reload.live_edit_active {
            return true;
        }
        let key = file.map(|f| normalize_path_string(Path::new(f)));
        reload.pending_files.iter().any(|p| p.is_preview && key.as_ref().is_none_or(|k| *k == p.file_name))
            || match &key {
                Some(k) => reload.pending_reverts.contains(k),
                None => !reload.pending_reverts.is_empty(),
            }
    }

    pub fn active_preview_text(&self, file: &str) -> Option<String> {
        let key = normalize_path_string(Path::new(file));
        self.script_data.live_reload.preview_files.read().unwrap().get(&key).cloned()
    }

    pub fn install_preview_text(&mut self, file: &str, text: String) {
        let key = normalize_path_string(Path::new(file));
        self.script_data.live_reload.preview_files.write().unwrap().insert(key, text);
    }

    pub fn clear_preview_text(&mut self, file: &str) {
        let key = normalize_path_string(Path::new(file));
        let reload = &mut self.script_data.live_reload;
        reload.preview_baselines.remove(&key);
        reload.pending_reverts.remove(&key);
        reload.preview_files.write().unwrap().remove(&key);
        reload.pending_files.retain(|change| !change.is_preview || change.file_name != key);
    }

    pub fn queue_preview_file_change(&mut self, file_name: &str, content: String) {
        let file_name = normalize_path_string(Path::new(file_name));
        let reload = &mut self.script_data.live_reload;
        reload.pending_reverts.remove(&file_name);
        reload.pending_files.push(PendingLiveChange {
            file_name, content, is_preview: true,
        });
    }

    /// Drop every override that a hot reload installed for this file, so the
    /// compiled-in `script_mod!` code is what runs again, and queue the live
    /// edit that re-runs the modules. Returns how many overrides went.
    ///
    /// Queueing the disk text does not do this: the scanner's normalized code
    /// never equals the macro's reconstruction of the same block, so it would
    /// only replace one override with an equivalent one.
    pub fn revert_live_edit_file(&mut self, file_name: &str) -> usize {
        self.clear_preview_text(file_name);
        let Some(script_vm) = self.script_vm.as_ref() else {
            return 0;
        };
        let file_name = normalize_path_string(Path::new(file_name));
        let sites = collect_compiled_sites_for_file(script_vm, &file_name);
        let removed = self.drop_live_edit_overrides(sites);
        if removed > 0 {
            self.script_data.live_reload.pending_reverts.insert(file_name);
        }
        removed
    }

    /// Drops the hot-reload overrides of `sites`; how many there were.
    fn drop_live_edit_overrides(&mut self, sites: Vec<CompiledScriptModSite>) -> usize {
        let keys = sites.into_iter().map(|site| site.key);
        let mut removed = 0;
        {
            let overrides = &self.script_data.live_reload.script_mod_overrides;
            for key in keys {
                if overrides.remove(&key) {
                    removed += 1;
                }
            }
        }
        if removed > 0 {
            self.script_data.live_reload.overrides_changed = true;
        }
        removed
    }

    /// How many `script_mod!` blocks currently run on hot-reloaded text
    /// instead of their compiled-in code.
    pub fn live_edit_override_count(&self) -> usize {
        self.script_data.live_reload.script_mod_overrides.len()
    }

    pub fn start_hot_reload_file_observer_if_requested(&mut self) {
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        self.start_desktop_hot_reload_file_observer_if_requested();
    }

    pub(crate) fn handle_live_edit(&mut self) -> LiveEditTrigger {
        handle_cx_live_edit(self)
    }
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
impl Cx {
    fn start_desktop_hot_reload_file_observer_if_requested(&mut self) {
        if !hot_reload_requested_from_args() {
            return;
        }
        if self.script_data.live_reload.file_observer.is_some() {
            return;
        }

        let Some(script_vm) = self.script_vm.as_ref() else {
            return;
        };
        let Some(plan) = collect_hot_reload_watch_plan(script_vm) else {
            return;
        };

        let (tx, rx) = channel::<StudioToApp>();
        let logger = LiveReloadLogger::new(
            |message| crate::log!("{}", message),
            |message| crate::error!("{}", message),
        );
        let watcher = start_live_reload_watcher(
            plan,
            move |change: LiveReloadFileChange| {
                tx.send(StudioToApp::LiveChange {
                    file_name: change.file_name,
                    content: change.content,
                })
                .map_err(|_| "channel closed".to_string())?;
                SignalToUI::set_internal_signal();
                Ok(())
            },
            logger,
        );

        match watcher {
            Ok(watcher) => {
                Cx::set_control_channel(rx);
                self.script_data.live_reload.file_observer =
                    Some(DesktopHotReloadWatcher { _watcher: watcher });
            }
            Err(err) => {
                crate::error!("hot reload watcher unavailable: {}", err);
            }
        }
    }
}

fn handle_cx_live_edit(cx: &mut Cx) -> LiveEditTrigger {
    // Process file changes first so a real DSL hot-reload always wins
    // over a (cheaper) manual request — the file path also updates the
    // `script_mod_overrides` map that subsequent `script_mod` re-runs
    // consult, and we want that done before the LiveEdit fires.
    let file_changed = handle_cx_live_edit_files(cx);
    let reverted = std::mem::take(&mut cx.script_data.live_reload.overrides_changed);
    cx.script_data.live_reload.pending_reverts.clear();
    let code_patched = std::mem::take(&mut cx.script_data.live_reload.code_patched);
    let manual = std::mem::take(&mut cx.pending_live_edit_request);

    if file_changed || reverted {
        LiveEditTrigger::FileChange
    } else if code_patched {
        LiveEditTrigger::CodePatch
    } else if manual {
        LiveEditTrigger::Manual
    } else {
        LiveEditTrigger::None
    }
}

impl Cx {
    /// Check a file's text the way a hot reload would before installing it:
    /// every `script_mod!` block the runtime compiled from the file is found,
    /// the placeholder counts match, and each body parses. The design overlay
    /// runs this on an edit before it queues the text as a preview, so a
    /// broken edit is refused with the parser's message instead of being
    /// rejected silently in the log. Nothing is installed.
    pub fn validate_live_edit_text(&mut self, file_name: &str, content: &str) -> Result<(), String> {
        let Some(script_vm) = self.script_vm.as_mut() else {
            return Err("no script VM".to_string());
        };
        let file_name = normalize_path_string(Path::new(file_name));
        let compiled_sites = collect_compiled_sites_for_file(script_vm, &file_name);
        if compiled_sites.is_empty() {
            return Err(format!("no compiled script_mod! blocks for {}", file_name));
        }
        let extracted = extract_script_mods_from_rust_file(&file_name, content)?;
        if extracted.len() != compiled_sites.len() {
            return Err(format!(
                "script_mod! block count changed: runtime has {}, file has {}",
                compiled_sites.len(),
                extracted.len()
            ));
        }
        for (site, extracted) in compiled_sites.iter().zip(extracted.iter()) {
            if extracted.rust_value_count != site.values.len() {
                return Err(format!(
                    "placeholder count changed at {}: expected {} #(…) values, found {}",
                    format_script_mod_site(site),
                    site.values.len(),
                    extracted.rust_value_count
                ));
            }
            let mut tokenizer = ScriptTokenizer::default();
            let mut parser = ScriptParser::default();
            tokenizer.tokenize(&extracted.code, script_vm.heap_mut());
            tokenizer.finish(script_vm.heap_mut());
            parser.parse(
                &tokenizer,
                &site.file_name,
                (extracted.first_token_line, extracted.first_token_column),
                &site.values,
            );
            if parser.had_error() {
                let detail = parser.first_error().unwrap_or("parse error").to_owned();
                return Err(format!("{}: {}", format_script_mod_site(site), detail));
            }
        }
        Ok(())
    }

    /// Install one file's text as its blocks' overrides, the way a live edit
    /// would, without queueing a live edit: for a host that re-runs the
    /// file's templates itself. The same gate applies (block count,
    /// placeholder count, a parse of every changed block). Returns whether
    /// the overrides changed; text equal to the compiled code removes them.
    pub fn install_live_edit_text(&mut self, file_name: &str, content: &str) -> Result<bool, String> {
        let file_name = normalize_path_string(Path::new(file_name));
        let Some(script_vm) = self.script_vm.as_mut() else {
            return Err("no script VM".to_string());
        };
        let compiled_sites = collect_compiled_sites_for_file(script_vm, &file_name);
        if compiled_sites.is_empty() {
            return Err(format!("{} has no compiled script_mod! block", file_name));
        }
        let extracted = extract_script_mods_from_rust_file(&file_name, content)?;
        if extracted.len() != compiled_sites.len() {
            return Err(format!(
                "block count changed: runtime has {}, file has {}",
                compiled_sites.len(),
                extracted.len()
            ));
        }
        let current = self.script_data.live_reload.script_mod_overrides.snapshot();
        let mut next = current.clone();
        for (site, extracted) in compiled_sites.iter().zip(extracted.iter()) {
            if extracted.rust_value_count != site.values.len() {
                return Err(format!(
                    "placeholder count changed at {}: expected {} #(…) values, found {}",
                    format_script_mod_site(site),
                    site.values.len(),
                    extracted.rust_value_count
                ));
            }
            let effective = current.get(&site.key).map(String::as_str).unwrap_or(site.original_code.as_str());
            if extracted.code != effective
                && extracted.code != site.original_code
                && !validate_extracted_script_mod(script_vm, site, extracted)
            {
                return Err(format!("{}: the block does not parse", format_script_mod_site(site)));
            }
        }
        for (site, extracted) in compiled_sites.into_iter().zip(extracted.into_iter()) {
            if extracted.code == site.original_code {
                next.remove(&site.key);
            } else {
                next.insert(site.key, extracted.code);
            }
        }
        if next == current {
            return Ok(false);
        }
        self.script_data.live_reload.script_mod_overrides.replace(next);
        Ok(true)
    }

    /// Resolve the path of the file a compiled block came from, as the
    /// runtime knows it: the first candidate that exists on disk.
    pub fn resolve_script_mod_path(script_mod: &ScriptMod) -> Option<String> {
        resolve_script_mod_file_candidates(script_mod)
            .into_iter()
            .map(|candidate| normalize_path_string(Path::new(&candidate)))
            .find(|candidate| Path::new(candidate).is_file())
    }
}

fn handle_cx_live_edit_files(cx: &mut Cx) -> bool {
    let pending = std::mem::take(&mut cx.script_data.live_reload.pending_files);
    if pending.is_empty() {
        return false;
    }

    let mut latest_by_file = BTreeMap::new();
    for change in pending {
        latest_by_file.insert(
            normalize_path_string(Path::new(&change.file_name)),
            change,
        );
    }

    for (file, change) in &latest_by_file {
        if !change.is_preview {
            cx.clear_preview_text(file);
        }
    }

    let has_preview = latest_by_file.values().any(|change| change.is_preview);
    // The batch is atomic. If any file prevents installation, verify must
    // see the failure even though no LiveEdit event will reach the app.
    let mut reject = |file: &str, message: String| {
        if has_preview { cx.live_edit_errors.push(message.clone()); }
        log_live_reload_file_error(file, message);
        false
    };

    let Some(script_vm) = cx.script_vm.as_mut() else {
        return reject("live_reload", "no script VM available".into());
    };

    let current_overrides = cx
        .script_data
        .live_reload
        .script_mod_overrides
        .snapshot();
    let mut next_overrides = current_overrides.clone();

    let mut processed_files = 0usize;
    for (file_name, change) in latest_by_file {
        let content = change.content;
        processed_files += 1;
        let compiled_sites = collect_compiled_sites_for_file(script_vm, &file_name);
        if compiled_sites.is_empty() {
            if change.is_preview {
                return reject(&file_name, format!("no compiled script_mod! blocks for {file_name}"));
            }
            continue;
        }

        let extracted = match extract_script_mods_from_rust_file(&file_name, &content) {
            Ok(extracted) => extracted,
            Err(err) => {
                return reject(&file_name, err);
            }
        };

        if extracted.len() != compiled_sites.len() {
            return reject(
                &file_name,
                format!(
                    "hot reload could not match script_mod! blocks for {}: runtime has {}, file has {}",
                    file_name,
                    compiled_sites.len(),
                    extracted.len()
                ),
            );
        }

        for (site, extracted) in compiled_sites.iter().zip(extracted.iter()) {
            if extracted.rust_value_count != site.values.len() {
                return reject(
                    &file_name,
                    format!(
                        "hot reload placeholder mismatch in {}: expected {} #(…) values, found {}",
                        file_name,
                        site.values.len(),
                        extracted.rust_value_count
                    ),
                );
            }

            let current_effective = current_overrides
                .get(&site.key)
                .map(String::as_str)
                .unwrap_or(site.original_code.as_str());

            if extracted.code == current_effective {
                continue;
            }

            if extracted.code == site.original_code {
                continue;
            }

            if !validate_extracted_script_mod(script_vm, site, extracted) {
                return reject(&file_name, format!("live_reload validation failed for {}", format_script_mod_site(site)));
            }
        }

        for (site, extracted) in compiled_sites.into_iter().zip(extracted.into_iter()) {
            if extracted.code == site.original_code {
                next_overrides.remove(&site.key);
            } else {
                next_overrides.insert(site.key, extracted.code);
            }
        }
    }

    if next_overrides == current_overrides {
        // A preview hook can install the text and then defer rebuilding the
        // tree to this reload. Its overrides already match in that case.
        return has_preview;
    }

    cx.script_data.live_reload.script_mod_overrides.replace(next_overrides);
    // Name the files: a PERSISTENT override at every cold launch means some
    // file permanently differs from its compiled-in copy — that's a build
    // staleness bug to chase, not a feature.
    let override_files: Vec<String> = cx
        .script_data
        .live_reload
        .script_mod_overrides
        .snapshot()
        .keys()
        .map(|key| format!("{:?}", key))
        .collect();
    crate::log!(
        "hot reload applied {} override(s) from {} file change(s): {}",
        override_files.len(),
        processed_files,
        override_files.join(", ")
    );
    true
}

fn collect_compiled_sites_for_file(
    script_vm: &crate::makepad_script::ScriptVmBase,
    file_name: &str,
) -> Vec<CompiledScriptModSite> {
    let mut sites = Vec::new();
    let mut seen = HashSet::<ScriptModKey>::new();

    for index in 0..script_vm.body_count() {
        let body = script_vm.body_module_read(index);
        // The Rust file scanner sees only static `script_mod!` blocks.
        let Some(script_mod) = body.script_mod() else { continue; };
        let Some(compiled_file_name) = resolve_matching_script_mod_file(script_mod, file_name)
        else {
            continue;
        };
        let key = ScriptModKey::from_script_mod(script_mod);
        if !seen.insert(key.clone()) {
            continue;
        }
        sites.push(CompiledScriptModSite {
            key,
            file_name: compiled_file_name,
            original_code: script_mod.view().code.to_owned(),
            values: script_mod.view().values.to_vec(),
        });
    }

    sites.sort_by_key(|site| (site.key.line(), site.key.column()));
    sites
}

fn validate_extracted_script_mod(
    script_vm: &mut crate::makepad_script::ScriptVmBase,
    site: &CompiledScriptModSite,
    extracted: &ExtractedScriptMod,
) -> bool {
    script_vm.validate_script(&extracted.code, &site.file_name, extracted.first_token_line, extracted.first_token_column, &site.values)
}

fn format_script_mod_site(site: &CompiledScriptModSite) -> String {
    format!("{}:{}:{}", site.file_name, site.key.line(), site.key.column())
}

fn log_live_reload_file_error(file_name: &str, message: String) {
    crate::log::log_with_level(file_name, 0, 0, 0, 0, message, crate::log::LogLevel::Error);
}

fn resolve_matching_script_mod_file(
    script_mod: &ScriptMod,
    changed_file_name: &str,
) -> Option<String> {
    // every match below has the changed file's name: another file's body is none, without the
    // path work (it ran for each of the program's bodies, twice per patch: ~6 ms each in a large app)
    fn name(p: &str) -> &str {
        p.rsplit(['/', '\\']).next().unwrap_or("")
    }
    if script_mod.view().file.is_empty() || name(script_mod.view().file) != name(changed_file_name) {
        return None;
    }
    let changed_file_name = normalize_path_string(Path::new(changed_file_name));

    let raw_file = normalize_relative_path_string(Path::new(script_mod.view().file));
    if raw_file == changed_file_name {
        return Some(changed_file_name);
    }

    if resolve_script_mod_file_candidates(script_mod)
        .into_iter()
        .any(|candidate| candidate == changed_file_name)
    {
        return Some(changed_file_name);
    }

    // `file!()` can be workspace-relative under cargo builds, so allow the
    // absolute Studio path to match a sufficiently-specific path suffix.
    if path_has_component_suffix(Path::new(&changed_file_name), Path::new(&raw_file), 3) {
        return Some(changed_file_name);
    }

    // For crate-relative paths like `src/main.rs`, anchor the suffix with the
    // crate directory name so we do not match every `src/main.rs` in the repo.
    if !script_mod.view().cargo_manifest_path.is_empty() {
        let manifest_path = Path::new(script_mod.view().cargo_manifest_path);
        if let Some(crate_dir) = manifest_path.file_name() {
            let anchored = PathBuf::from(crate_dir).join(Path::new(&raw_file));
            if path_has_component_suffix(Path::new(&changed_file_name), &anchored, 3) {
                return Some(changed_file_name);
            }
        }
    }

    None
}

fn resolve_script_mod_file_candidates(script_mod: &ScriptMod) -> Vec<String> {
    if script_mod.view().file.is_empty() {
        return Vec::new();
    }
    let file_path = Path::new(script_mod.view().file);
    let mut candidates = Vec::new();

    if file_path.is_absolute() {
        push_unique_candidate(&mut candidates, file_path.to_path_buf());
        return candidates;
    }

    if let Ok(cwd) = std::env::current_dir() {
        push_unique_candidate(&mut candidates, cwd.join(file_path));
    }

    if !script_mod.view().cargo_manifest_path.is_empty() {
        let manifest_path = Path::new(script_mod.view().cargo_manifest_path);
        for ancestor in manifest_path.ancestors() {
            push_unique_candidate(&mut candidates, ancestor.join(file_path));
        }
    } else {
        push_unique_candidate(&mut candidates, file_path.to_path_buf());
    }

    candidates
}

/// Under `makepad run` a source edit is a compiler patch: the `script_mod!` fns of the edited
/// file run the new code, but the VM keeps the design it evaluated from them. A patched file
/// with compiled `script_mod!` blocks drops its hot-reload overrides (the patched code is the
/// file's text now) and the next live edit re-runs the modules, which evaluates the patched
/// fns, and re-applies them to the live widgets: the design edit shows up live. No file is
/// read, so this works wherever the program runs (a device's packed sources included).
#[cfg(relax)]
impl Cx {
    /// A patch's designs run again as [`design_rerun`] says: `Reload` as an edit of their text,
    /// `Rebake` keeping their text, overrides and what code set at run time.
    pub fn take_live_patch(&mut self, patched: &std::relax::Patched) {
        match design_rerun(patched) {
            Some(crate::makepad_script::Apply::Reload) => for file in &patched.files { self.live_code_patched(file) },
            Some(_) => for file in &patched.files { self.live_code_rebaked(file) },
            None => {}
        }
    }

    pub(crate) fn live_code_patched(&mut self, file_name: &str) {
        self.clear_preview_text(file_name);
        let Some((file_name, sites)) = self.patched_design_sites(file_name) else { return };
        crate::log!("live design: {} was patched: its script_mod! design runs again", file_name);
        self.drop_live_edit_overrides(sites);
        self.script_data.live_reload.overrides_changed = true;
    }

    /// A patch of a design's file that left the design's text as it was (a layout, an item added
    /// or removed): its design runs again with its overrides, keeping what code set.
    fn live_code_rebaked(&mut self, file_name: &str) {
        let Some((file_name, _)) = self.patched_design_sites(file_name) else { return };
        crate::log!("live design: {} was patched, its script_mod! text unchanged: its design runs again, keeping what code set", file_name);
        self.script_data.live_reload.code_patched = true;
    }

    /// The normalized `file_name` and its compiled `script_mod!` sites, when the file has a
    /// design: sites of its own, or modules only an isolate registered (a game's material lane,
    /// in its level isolate), which the pass registers again on it.
    fn patched_design_sites(&mut self, file_name: &str) -> Option<(String, Vec<CompiledScriptModSite>)> {
        let script_vm = self.script_vm.as_ref()?;
        let file_name = normalize_path_string(Path::new(file_name));
        let sites = collect_compiled_sites_for_file(script_vm, &file_name);
        let in_isolate = sites.is_empty()
            && crate::script::reload::any_other_vm(self, &mut |vm| !collect_compiled_sites_for_file(vm, &file_name).is_empty());
        (!sites.is_empty() || in_isolate).then_some((file_name, sites))
    }
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn hot_reload_requested_from_args() -> bool {
    std::env::args().any(|arg| arg == "--hot")
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn collect_hot_reload_watch_plan(
    script_vm: &crate::makepad_script::ScriptVmBase,
) -> Option<HotReloadWatchPlan> {
    let excluded_manifest_paths = excluded_hot_reload_manifest_paths();
    let mut roots = BTreeMap::<String, WatchRoot>::new();
    let mut files_by_root = HashMap::<String, Vec<String>>::new();
    let mut initial_contents = HashMap::<String, String>::new();

    for index in 0..script_vm.body_count() {
        let body = script_vm.body_module_read(index);
        let Some(script_mod) = body.script_mod() else { continue; };
        let Some(root) = hot_reload_root_for_script_mod(script_mod, &excluded_manifest_paths)
        else {
            continue;
        };
        let Some(file_name) = resolve_script_mod_file_for_watch(script_mod) else {
            continue;
        };

        let path = PathBuf::from(&file_name);
        if !path.is_file() {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };

        roots.entry(root.clone()).or_insert_with(|| WatchRoot {
            mount: root.clone(),
            path: PathBuf::from(&root),
        });

        initial_contents.entry(file_name.clone()).or_insert(content);
        files_by_root.entry(root).or_default().push(file_name);
    }

    if initial_contents.is_empty() {
        return None;
    }

    for files in files_by_root.values_mut() {
        files.sort();
        files.dedup();
    }

    Some(HotReloadWatchPlan {
        roots: roots.into_values().collect(),
        files_by_root,
        initial_contents,
    })
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn excluded_hot_reload_manifest_paths() -> HashSet<String> {
    let platform_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    [
        platform_dir.to_path_buf(),
        platform_dir.join("script"),
        platform_dir.join("../draw"),
    ]
    .into_iter()
    .map(|path| normalize_path_string(&path))
    .collect()
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn hot_reload_root_for_script_mod(
    script_mod: &ScriptMod,
    excluded_manifest_paths: &HashSet<String>,
) -> Option<String> {
    let manifest_path = (!script_mod.view().cargo_manifest_path.is_empty())
        .then(|| normalize_path_string(Path::new(script_mod.view().cargo_manifest_path)));
    match manifest_path {
        Some(path) if excluded_manifest_paths.contains(&path) => None,
        Some(path) => Some(path),
        None => resolve_script_mod_file_for_watch(script_mod)
            .and_then(|path| Path::new(&path).parent().map(normalize_path_string)),
    }
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn resolve_script_mod_file_for_watch(script_mod: &ScriptMod) -> Option<String> {
    let candidates = resolve_script_mod_file_candidates(script_mod);
    candidates
        .iter()
        .find(|candidate| Path::new(candidate.as_str()).is_file())
        .cloned()
        .or_else(|| candidates.into_iter().next())
}

fn push_unique_candidate(candidates: &mut Vec<String>, path: PathBuf) {
    let normalized = normalize_path_string(&path);
    if !candidates.iter().any(|candidate| candidate == &normalized) {
        candidates.push(normalized);
    }
}

fn path_has_component_suffix(path: &Path, suffix: &Path, min_components: usize) -> bool {
    let path_components = normalized_path_components(path);
    let suffix_components = normalized_path_components(suffix);
    if suffix_components.len() < min_components || suffix_components.len() > path_components.len() {
        return false;
    }
    path_components[path_components.len() - suffix_components.len()..] == suffix_components
}

fn normalized_path_components(path: &Path) -> Vec<String> {
    normalize_path(path)
        .components()
        .filter_map(|component| match component {
            std::path::Component::Prefix(prefix) => {
                Some(prefix.as_os_str().to_string_lossy().to_string())
            }
            std::path::Component::Normal(part) => Some(part.to_string_lossy().to_string()),
            std::path::Component::ParentDir => Some("..".to_string()),
            std::path::Component::RootDir | std::path::Component::CurDir => None,
        })
        .collect()
}

fn extract_script_mods_from_rust_file(
    file_name: &str,
    source: &str,
) -> Result<Vec<ExtractedScriptMod>, String> {
    Ok(scan_script_mod_blocks(file_name, source)?
        .into_iter()
        .map(|block| ExtractedScriptMod {
            code: block.code,
            rust_value_count: block.rust_value_count,
            first_token_line: block.first_token_line,
            first_token_column: block.first_token_column,
        })
        .collect())
}

fn scan_script_mod_blocks(
    file_name: &str,
    source: &str,
) -> Result<Vec<ScriptModBlock>, String> {
    let bytes = source.as_bytes();
    let mut i = 0;
    let mut extracted = Vec::new();

    while i < bytes.len() {
        if let Some(end) = skip_non_code_segment(bytes, i)? {
            i = end;
            continue;
        }

        if is_ident_start(bytes[i]) {
            let ident_start = i;
            i += 1;
            while i < bytes.len() && is_ident_continue(bytes[i]) {
                i += 1;
            }

            if &source[ident_start..i] == "script_mod" {
                let mut j = skip_ws_and_comments(bytes, i)?;
                if bytes.get(j) == Some(&b'!') {
                    j += 1;
                    j = skip_ws_and_comments(bytes, j)?;
                    if bytes.get(j) == Some(&b'{') {
                        let end = find_matching_delim(bytes, j, b'{', b'}')?;
                        let body_start = j + 1;
                        let body = &source[body_start..end];
                        let body_pos = position_after_index(source, j);
                        let mut block = normalize_script_mod_body(file_name, body, body_pos)?;
                        block.body_start = body_start;
                        block.body_end = end;
                        block.code_start += body_start;
                        for range in &mut block.placeholders {
                            range.start += body_start;
                            range.end += body_start;
                        }
                        extracted.push(block);
                        i = end + 1;
                        continue;
                    }
                }
            }
            continue;
        }

        i += utf8_char_len(bytes[i]);
    }

    Ok(extracted)
}

fn normalize_script_mod_body(
    file_name: &str,
    body: &str,
    start_pos: FilePos,
) -> Result<ScriptModBlock, String> {
    let bytes = body.as_bytes();
    let mut i = 0;
    let mut pos = start_pos;
    let mut out = String::with_capacity(body.len() + 1);
    let mut rust_value_count = 0;
    let mut first_token = None;
    let mut placeholders = Vec::new();
    let mut placeholder_code_ranges = Vec::new();

    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            let end = skip_line_comment(bytes, i);
            push_comment_whitespace(&mut out, &bytes[i..end]);
            bump_pos_bytes(&mut pos, &bytes[i..end]);
            i = end;
            continue;
        }

        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let end = skip_block_comment(bytes, i)?;
            // A `/** ... */` block is a Splash doc annotation, not a comment:
            // the macro hands the runtime the same text, and the tokenizer
            // keys field and object docs off it. Blanking it here (as every
            // plain comment is) made a hot-reloaded file lose its reflected
            // docs until the next rebuild.
            let is_doc = bytes.get(i + 2) == Some(&b'*') && end - i > 4;
            if is_doc {
                if first_token.is_none() {
                    first_token = Some(pos);
                }
                out.push_str(&body[i..end]);
            } else {
                push_comment_whitespace(&mut out, &bytes[i..end]);
            }
            bump_pos_bytes(&mut pos, &bytes[i..end]);
            i = end;
            continue;
        }

        if let Some((prefix_len, hashes)) = raw_string_prefix(bytes, i) {
            let segment_end = skip_raw_string(bytes, i, prefix_len, hashes)?;
            if first_token.is_none() {
                first_token = Some(pos);
            }
            out.push_str(&body[i..segment_end]);
            bump_pos_bytes(&mut pos, &bytes[i..segment_end]);
            i = segment_end;
            continue;
        }

        if bytes[i] == b'b' && bytes.get(i + 1) == Some(&b'"') {
            let segment_end = skip_quoted(bytes, i, 1, b'"')?;
            if first_token.is_none() {
                first_token = Some(pos);
            }
            out.push_str(&body[i..segment_end]);
            bump_pos_bytes(&mut pos, &bytes[i..segment_end]);
            i = segment_end;
            continue;
        }

        if bytes[i] == b'"' {
            let segment_end = skip_quoted(bytes, i, 0, b'"')?;
            if first_token.is_none() {
                first_token = Some(pos);
            }
            out.push_str(&body[i..segment_end]);
            bump_pos_bytes(&mut pos, &bytes[i..segment_end]);
            i = segment_end;
            continue;
        }

        if bytes[i] == b'b' && bytes.get(i + 1) == Some(&b'\'') {
            if let Some(segment_end) = char_literal_end(bytes, i, 1) {
                if first_token.is_none() {
                    first_token = Some(pos);
                }
                out.push_str(&body[i..segment_end]);
                bump_pos_bytes(&mut pos, &bytes[i..segment_end]);
                i = segment_end;
                continue;
            }
        }

        if let Some(segment_end) = char_literal_end(bytes, i, 0) {
            if first_token.is_none() {
                first_token = Some(pos);
            }
            out.push_str(&body[i..segment_end]);
            bump_pos_bytes(&mut pos, &bytes[i..segment_end]);
            i = segment_end;
            continue;
        }

        if bytes[i] == b'#' {
            if let Some(open_paren) = placeholder_open_paren(bytes, i)? {
                let segment_end = find_matching_delim(bytes, open_paren, b'(', b')')? + 1;
                if first_token.is_none() {
                    first_token = Some(pos);
                }
                let code_from = out.len();
                out.push_str(&format!("#({rust_value_count})"));
                placeholder_code_ranges.push(code_from..out.len());
                rust_value_count += 1;
                placeholders.push(i..segment_end);
                bump_pos_bytes(&mut pos, &bytes[i..segment_end]);
                i = segment_end;
                continue;
            }
        }

        let ch = body[i..]
            .chars()
            .next()
            .ok_or_else(|| format!("hot reload could not decode utf-8 in {}", file_name))?;
        if first_token.is_none() && !ch.is_whitespace() {
            first_token = Some(pos);
        }
        out.push(ch);
        let next = i + ch.len_utf8();
        bump_pos_bytes(&mut pos, &bytes[i..next]);
        i = next;
    }

    out.push(';');
    let first_token = first_token.unwrap_or(start_pos);

    // The runtime records a block's line as its FIRST TOKEN's line and adds
    // that to a row inside the code, so row 0 must be the first token's line.
    // The body begins right after the `{`, usually one line earlier: drop the
    // lines before the first token (their comments are blank by now) and keep
    // that line's indentation so columns still match the file.
    let mut code_start = 0;
    if let Some(first_ink) = out.find(|c: char| !c.is_whitespace()) {
        if let Some(last_newline) = out[..first_ink].rfind('\n') {
            code_start = last_newline + 1;
            out.drain(..code_start);
            for range in &mut placeholder_code_ranges {
                range.start -= code_start;
                range.end -= code_start;
            }
        }
    }

    Ok(ScriptModBlock {
        body_start: 0,
        body_end: 0,
        first_token_line: first_token.line,
        first_token_column: first_token.column,
        code: out,
        rust_value_count,
        placeholders,
        code_start,
        placeholder_code_ranges,
    })
}

fn position_after_index(source: &str, index: usize) -> FilePos {
    let mut pos = FilePos { line: 1, column: 1 };
    if index < source.len() {
        bump_pos_bytes(&mut pos, &source.as_bytes()[..=index]);
    }
    pos
}

fn bump_pos_bytes(pos: &mut FilePos, bytes: &[u8]) {
    for &byte in bytes {
        if byte == b'\n' {
            pos.line += 1;
            pos.column = 1;
        } else {
            pos.column += 1;
        }
    }
}

fn push_comment_whitespace(out: &mut String, bytes: &[u8]) {
    for &byte in bytes {
        if byte == b'\n' {
            out.push('\n');
        } else {
            out.push(' ');
        }
    }
}

fn placeholder_open_paren(bytes: &[u8], index: usize) -> Result<Option<usize>, String> {
    let mut i = index + 1;
    loop {
        i = skip_ascii_whitespace(bytes, i);
        if i >= bytes.len() {
            return Ok(None);
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i = skip_line_comment(bytes, i);
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = skip_block_comment(bytes, i)?;
            continue;
        }
        return Ok((bytes[i] == b'(').then_some(i));
    }
}

fn skip_ws_and_comments(bytes: &[u8], mut i: usize) -> Result<usize, String> {
    loop {
        i = skip_ascii_whitespace(bytes, i);
        if bytes.get(i) == Some(&b'/') && bytes.get(i + 1) == Some(&b'/') {
            i = skip_line_comment(bytes, i);
            continue;
        }
        if bytes.get(i) == Some(&b'/') && bytes.get(i + 1) == Some(&b'*') {
            i = skip_block_comment(bytes, i)?;
            continue;
        }
        return Ok(i);
    }
}

fn skip_ascii_whitespace(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn find_matching_delim(bytes: &[u8], mut i: usize, open: u8, close: u8) -> Result<usize, String> {
    let mut depth = 0usize;
    while i < bytes.len() {
        if let Some(end) = skip_non_code_segment(bytes, i)? {
            i = end;
            continue;
        }
        if bytes[i] == open {
            depth += 1;
            i += 1;
            continue;
        }
        if bytes[i] == close {
            depth -= 1;
            if depth == 0 {
                return Ok(i);
            }
            i += 1;
            continue;
        }
        i += utf8_char_len(bytes[i]);
    }
    Err("hot reload hit an unclosed delimiter while scanning Rust source".to_string())
}

pub(super) fn skip_non_code_segment(bytes: &[u8], i: usize) -> Result<Option<usize>, String> {
    if i >= bytes.len() {
        return Ok(None);
    }
    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
        return Ok(Some(skip_line_comment(bytes, i)));
    }
    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
        return Ok(Some(skip_block_comment(bytes, i)?));
    }
    if let Some((prefix_len, hashes)) = raw_string_prefix(bytes, i) {
        return Ok(Some(skip_raw_string(bytes, i, prefix_len, hashes)?));
    }
    if bytes[i] == b'b' && bytes.get(i + 1) == Some(&b'"') {
        return Ok(Some(skip_quoted(bytes, i, 1, b'"')?));
    }
    if bytes[i] == b'"' {
        return Ok(Some(skip_quoted(bytes, i, 0, b'"')?));
    }
    if bytes[i] == b'b' && bytes.get(i + 1) == Some(&b'\'') {
        if let Some(end) = char_literal_end(bytes, i, 1) {
            return Ok(Some(end));
        }
    }
    if let Some(end) = char_literal_end(bytes, i, 0) {
        return Ok(Some(end));
    }
    Ok(None)
}

fn raw_string_prefix(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    if i >= bytes.len() {
        return None;
    }

    let (mut j, prefix_len) = if bytes[i] == b'r' && bytes.get(i + 1) == Some(&b'b') {
        (i + 2, 2)
    } else if bytes[i] == b'b' && bytes.get(i + 1) == Some(&b'r') {
        (i + 2, 2)
    } else if bytes[i] == b'r' {
        (i + 1, 1)
    } else {
        return None;
    };

    let mut hashes = 0usize;
    while bytes.get(j) == Some(&b'#') {
        hashes += 1;
        j += 1;
    }
    if bytes.get(j) != Some(&b'"') {
        return None;
    }
    Some((prefix_len + 1 + hashes + 1, hashes))
}

fn skip_raw_string(
    bytes: &[u8],
    i: usize,
    prefix_len: usize,
    hashes: usize,
) -> Result<usize, String> {
    let mut j = i + prefix_len;
    while j < bytes.len() {
        if bytes[j] == b'"'
            && j + hashes < bytes.len()
            && bytes[j + 1..j + 1 + hashes]
                .iter()
                .all(|byte| *byte == b'#')
        {
            return Ok(j + 1 + hashes);
        }
        j += 1;
    }
    Err("hot reload hit an unterminated raw string".to_string())
}

fn skip_quoted(bytes: &[u8], i: usize, prefix_len: usize, quote: u8) -> Result<usize, String> {
    let mut j = i + prefix_len + 1;
    while j < bytes.len() {
        if bytes[j] == b'\\' {
            j += 1;
            if j < bytes.len() {
                j += 1;
            }
            continue;
        }
        if bytes[j] == quote {
            return Ok(j + 1);
        }
        j += 1;
    }
    Err("hot reload hit an unterminated string literal".to_string())
}

fn char_literal_end(bytes: &[u8], i: usize, prefix_len: usize) -> Option<usize> {
    let quote_index = i + prefix_len;
    if quote_index >= bytes.len() || bytes[quote_index] != b'\'' {
        return None;
    }

    let mut j = quote_index + 1;
    if j >= bytes.len() {
        return None;
    }

    if bytes[j] == b'\\' {
        j += 1;
        if j >= bytes.len() {
            return None;
        }
        if bytes[j] == b'u' && bytes.get(j + 1) == Some(&b'{') {
            j += 2;
            while j < bytes.len() && bytes[j] != b'}' && bytes[j] != b'\n' {
                j += 1;
            }
            if j >= bytes.len() || bytes[j] != b'}' {
                return None;
            }
            j += 1;
        } else {
            j += 1;
        }
    } else {
        if bytes[j] == b'\'' || bytes[j] == b'\n' {
            return None;
        }
        j += utf8_char_len(bytes[j]);
    }

    (bytes.get(j) == Some(&b'\'')).then_some(j + 1)
}

fn skip_line_comment(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

fn skip_block_comment(bytes: &[u8], mut i: usize) -> Result<usize, String> {
    let mut depth = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            depth += 1;
            i += 2;
            continue;
        }
        if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return Ok(i);
            }
            continue;
        }
        i += 1;
    }
    Err("hot reload hit an unterminated block comment".to_string())
}

fn is_ident_start(byte: u8) -> bool {
    byte == b'_' || byte.is_ascii_alphabetic()
}

fn is_ident_continue(byte: u8) -> bool {
    byte == b'_' || byte.is_ascii_alphanumeric()
}

fn utf8_char_len(byte: u8) -> usize {
    if byte < 0x80 {
        1
    } else if byte & 0b1110_0000 == 0b1100_0000 {
        2
    } else if byte & 0b1111_0000 == 0b1110_0000 {
        3
    } else {
        4
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod eval_beside_script_mod_fixture {
        use crate::makepad_script::*;
        script_mod! {
            let seed = #(1.0)
            seed + 9
        }
    }

    #[test]
    fn script_eval_beside_script_mod_keeps_runtime_site_count_at_one() {
        use crate::makepad_script::{script, script_eval};

        let mut cx = Cx::new(Box::new(|_, _| {}));
        let initial = cx.with_vm(|vm| {
            let value = eval_beside_script_mod_fixture::script_mod(vm);
            let _ = script_eval!(vm, { mod.live_reload_test_state = { count: 0 } true });
            let _ = vm.eval(script! { mod.live_reload_test_state.count = 1 true });
            let _ = vm.eval(ScriptMod::new(
                env!("CARGO_MANIFEST_DIR"), module_path!(), file!(), 1, 1, "1;", &[],
            ));
            value
        });
        assert_eq!(initial.as_f64(), Some(10.0));

        let file = cx.preview_source_file(file!()).expect("script_mod! fixture registers this file");
        let sites = collect_compiled_sites_for_file(cx.script_vm.as_ref().unwrap(), &file);
        assert_eq!(sites.len(), 1, "runtime must count only the script_mod! block");

        let edited_source = r#"
            script_mod! {
                let seed = #(1.0)
                seed + 41
            }
            fn runtime(vm: &mut ScriptVm) {
                script_eval!(vm, { mod.live_reload_test_state.count += 1 });
            }
        "#;
        let extracted = extract_script_mods_from_rust_file(&file, edited_source).unwrap();
        assert_eq!(extracted.len(), 1, "file scanner sees only the script_mod! block");

        cx.validate_live_edit_text(&file, edited_source)
            .expect("validate_live_edit_text succeeds with runtime 1 == file 1");
        assert!(
            cx.install_live_edit_text(&file, edited_source)
                .expect("install_live_edit_text succeeds with runtime 1 == file 1"),
            "edited block installs an override"
        );
        let reloaded = cx.with_vm(|vm| vm.with_reload(eval_beside_script_mod_fixture::script_mod));
        assert_eq!(reloaded.as_f64(), Some(42.0), "installed override runs on reload");

        let hot_edited = edited_source.replace("seed + 41", "seed + 99");
        cx.script_data.live_reload.queue_file_change(file, hot_edited);
        assert!(handle_cx_live_edit_files(&mut cx), "ordinary hot-reload path accepts the file");
        let hot_reloaded = cx.with_vm(|vm| vm.with_reload(eval_beside_script_mod_fixture::script_mod));
        assert_eq!(hot_reloaded.as_f64(), Some(100.0), "hot-reloaded override runs on reload");
    }

    #[test]
    fn extracts_multiple_script_mods() {
        let source = r#"
        script_mod! {
            use mod.widgets.*
        }

        fn helper() {}

        script_mod!{
            mod.widgets.Button = Button{}
        }
        "#;

        let extracted = extract_script_mods_from_rust_file("/tmp/test.rs", source).unwrap();
        assert_eq!(extracted.len(), 2);
        assert!(extracted[0].code.contains("use mod.widgets.*"));
        assert!(extracted[1].code.contains("mod.widgets.Button = Button{}"));
    }

    #[test]
    fn rewrites_rust_values_but_keeps_colors() {
        let source = r#"
        script_mod! {
            value: #(foo(bar))
            color: #x2ecc71
            color2: #fff
            other: # (baz)
        }
        "#;

        let extracted = extract_script_mods_from_rust_file("/tmp/test.rs", source).unwrap();
        let code = &extracted[0].code;
        assert!(code.contains("value: #(0)"));
        assert!(code.contains("color: #x2ecc71"));
        assert!(code.contains("color2: #fff"));
        assert!(code.contains("other: #(1)"));
        assert_eq!(extracted[0].rust_value_count, 2);
    }

    #[test]
    fn ignores_comments_and_strings_when_finding_macros() {
        let source = r#"
        // script_mod! { ignored }
        let _ = "script_mod! { also_ignored }";
        script_mod! {
            text: "/* not a comment */"
            /* comment with script_mod! { ignored } */
            value: #(foo)
        }
        "#;

        let extracted = extract_script_mods_from_rust_file("/tmp/test.rs", source).unwrap();
        assert_eq!(extracted.len(), 1);
        let code = &extracted[0].code;
        assert!(code.contains("text: \"/* not a comment */\""));
        assert!(code.contains("value: #(0)"));
        assert!(!code.contains("ignored"));
    }

    #[test]
    fn matches_workspace_relative_runtime_file_against_absolute_change_path() {
        let script_mod = ScriptMod::new("/Users/me/makepad/makepad/examples/shader", "", "examples/shader/src/main.rs", 0, 0, "", &[]);

        let matched = resolve_matching_script_mod_file(
            &script_mod,
            "/Users/me/makepad/makepad/examples/shader/src/main.rs",
        );
        assert_eq!(
            matched.as_deref(),
            Some("/Users/me/makepad/makepad/examples/shader/src/main.rs")
        );
    }

    #[test]
    fn matches_crate_relative_runtime_file_against_absolute_change_path() {
        let script_mod = ScriptMod::new("/Users/me/makepad/makepad/examples/shader", "", "src/main.rs", 0, 0, "", &[]);

        let matched = resolve_matching_script_mod_file(
            &script_mod,
            "/Users/me/makepad/makepad/examples/shader/src/main.rs",
        );
        assert_eq!(
            matched.as_deref(),
            Some("/Users/me/makepad/makepad/examples/shader/src/main.rs")
        );
    }

    #[test]
    fn does_not_match_short_unanchored_suffixes() {
        let script_mod = ScriptMod::new("", "", "main.rs", 0, 0, "", &[]);

        assert_eq!(
            resolve_matching_script_mod_file(
                &script_mod,
                "/Users/me/makepad/makepad/examples/shader/src/main.rs",
            ),
            None
        );
    }

    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    #[test]
    fn excludes_platform_script_and_draw_manifests_from_hot_reload() {
        let excluded = excluded_hot_reload_manifest_paths();
        assert!(excluded.contains(&normalize_path_string(Path::new(env!(
            "CARGO_MANIFEST_DIR"
        )))));
        assert!(excluded.contains(&normalize_path_string(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("script")
        )));
        assert!(excluded.contains(&normalize_path_string(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../draw")
        )));
    }
}
