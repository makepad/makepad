use crate::makepad_network::HttpRequest;
use crate::script::vm::*;
use crate::*;
use makepad_script::id;
use makepad_script::*;
use std::cell::RefCell;
use std::collections::HashMap;
#[cfg(not(target_arch = "wasm32"))]
use std::fs::File;
#[cfg(not(target_arch = "wasm32"))]
use std::io::Read;
#[cfg(any(test, target_arch = "wasm32"))]
use std::path::{Path, PathBuf};
use std::rc::Rc;

#[derive(Clone, Debug)]
pub enum CxScriptResourceData {
    NotLoaded,
    Loading,
    Loaded(Rc<Vec<u8>>),
    Error(String),
}

#[derive(Clone)]
pub struct CxScriptResource {
    pub abs_path: String,
    pub dependency_path: Option<String>,
    pub web_url: Option<String>,
    pub data: CxScriptResourceData,
    /// One handle per script heap that references this resource, WITH the
    /// heap it belongs to. Handle values are heap-local (a handle indexes
    /// its owning heap's handle table, and each heap's GC marks/sweeps it),
    /// so two isolates hand out equal values for different files: the pair
    /// is the identity, never the number alone (a clock module's alarm
    /// glyph once resolved to the host's speaker icon that way).
    pub handles: Vec<(usize, ScriptHandle)>,
}

impl CxScriptResource {
    /// Bytes held by this resource once loaded; 0 while pending or failed.
    pub fn loaded_len(&self) -> usize {
        match &self.data {
            CxScriptResourceData::Loaded(data) => data.len(),
            _ => 0,
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(self.data, CxScriptResourceData::Error(_))
    }

    pub fn has_handle(&self, heap_key: usize, handle: ScriptHandle) -> bool {
        self.handles.contains(&(heap_key, handle))
    }
}

/// Tracks an in-flight HTTP request that will populate a resource
pub struct CxScriptHttpResource {
    pub request_id: LiveId,
    pub abs_path: String,
}

#[derive(Default)]
pub struct CxScriptResources {
    pub resources: Rc<RefCell<Vec<CxScriptResource>>>,
    /// Per-heap path cache: (heap_key, abs_path) → that heap's LOCAL handle.
    /// Never hand one heap's cached handle to another heap (see
    /// [`CxScriptResource::handles`]).
    pub handles_by_abs_path: Rc<RefCell<HashMap<(usize, String), ScriptHandle>>>,
    pub http_resources: Vec<CxScriptHttpResource>,
    /// Bumped whenever a resource is registered or its load state moves
    /// (a load attempted, an HTTP response or error). A consumer that
    /// caches a negative answer ("this resource cannot be read") keys it on
    /// this, so a resource that appears later is asked for again.
    pub generation: std::cell::Cell<u64>,
    /// The crates whose directory was found missing ([`report_missing_crate_dir`]): each is
    /// said once.
    #[cfg(not(target_arch = "wasm32"))]
    missing_crate_dirs: Vec<String>,
}

impl CxScriptResources {
    /// Resolve a heap-local resource handle before storing it in Cx-owned
    /// renderer state. Different script heaps can use the same handle value.
    pub fn path_for_handle(&self, heap_key: usize, handle: ScriptHandle) -> Option<String> {
        self.handles_by_abs_path.borrow().iter()
            .find(|((heap, _), value)| *heap == heap_key && **value == handle)
            .map(|((_, path), _)| path.clone())
    }
    pub fn get_handle_by_abs_path(&self, heap_key: usize, abs_path: &str) -> Option<ScriptHandle> {
        self.handles_by_abs_path
            .borrow()
            .get(&(heap_key, abs_path.to_string()))
            .copied()
    }

    /// Forget everything heaps in `dead` owned — call this the moment a script
    /// heap is dropped WHOLESALE, rather than collected.
    ///
    /// A `heap_key` is an allocation address, so a heap that dies frees its key
    /// for the next heap to land on. The per-handle [`CxScriptResourceGc`] only
    /// runs when the owning heap's own GC sweeps that handle, which never
    /// happens for a heap that is simply dropped — so its `(heap_key, path)`
    /// entries outlive it, and the NEXT heap allocated at that address is
    /// handed a dead heap's handle index for a path it asks about. That index
    /// means nothing in the new heap's own (usually smaller) handle table, and
    /// nothing notices at the time: the value sits in a font object until that
    /// heap's next GC walks it and indexes out of bounds, in code that did
    /// nothing wrong.
    pub fn gc_heaps(&self, dead: &[usize]) {
        if dead.is_empty() {
            return;
        }
        let mut handles = self.handles_by_abs_path.borrow_mut();
        handles.retain(|(heap, _), _| !dead.contains(heap));
        prune_resource_handles(&mut self.resources.borrow_mut(), &handles);
    }

    pub fn insert_resource(&self, heap_key: usize, resource: CxScriptResource) {
        self.handles_by_abs_path.borrow_mut().insert(
            (heap_key, resource.abs_path.clone()),
            resource.handles[0].1,
        );
        self.resources.borrow_mut().push(resource);
        self.bump_generation();
    }

    /// See [`Self::generation`].
    pub fn bump_generation(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
    }

    /// Attach an additional heap's local handle to an existing resource entry
    /// (by path). Returns true if the entry existed.
    pub fn attach_handle_for_path(
        &self,
        heap_key: usize,
        abs_path: &str,
        handle: ScriptHandle,
    ) -> bool {
        let mut resources = self.resources.borrow_mut();
        if let Some(res) = resources.iter_mut().find(|v| v.abs_path == abs_path) {
            res.handles.push((heap_key, handle));
            self.handles_by_abs_path
                .borrow_mut()
                .insert((heap_key, abs_path.to_string()), handle);
            true
        } else {
            false
        }
    }

    /// Get the data for a resource by its owning heap and handle.
    pub fn get_data(&self, heap_key: usize, handle: ScriptHandle) -> Option<Rc<Vec<u8>>> {
        let resources = self.resources.borrow();
        if let Some(res) = resources.iter().find(|v| v.has_handle(heap_key, handle)) {
            if let CxScriptResourceData::Loaded(data) = &res.data {
                return Some(data.clone());
            }
        }
        None
    }

    /// Store HTTP response data into a resource by request_id.
    /// Returns true if a matching resource was found and updated.
    pub fn handle_http_response(&mut self, request_id: LiveId, data: Vec<u8>) -> bool {
        if let Some(idx) = self
            .http_resources
            .iter()
            .position(|r| r.request_id == request_id)
        {
            let path = self.http_resources.remove(idx).abs_path;
            let mut resources = self.resources.borrow_mut();
            if let Some(res) = resources.iter_mut().find(|r| r.abs_path == path) {
                res.data = CxScriptResourceData::Loaded(Rc::new(data));
                self.bump_generation();
                return true;
            }
        }
        false
    }

    /// Store HTTP error into a resource by request_id.
    /// Returns true if a matching resource was found and updated.
    pub fn handle_http_error(&mut self, request_id: LiveId, error: String) -> bool {
        if let Some(idx) = self
            .http_resources
            .iter()
            .position(|r| r.request_id == request_id)
        {
            let path = self.http_resources.remove(idx).abs_path;
            let mut resources = self.resources.borrow_mut();
            if let Some(res) = resources.iter_mut().find(|r| r.abs_path == path) {
                res.data = CxScriptResourceData::Error(error);
                self.bump_generation();
                return true;
            }
        }
        false
    }

    /// Check if a request_id belongs to an http_resource
    pub fn is_http_resource(&self, request_id: LiveId) -> bool {
        self.http_resources
            .iter()
            .any(|r| r.request_id == request_id)
    }
}

// ---------------------------------------------------------------------------
// Platform-specific resource loading
//
// Loading order depends on whether we are packaged or not:
//   - Desktop unpackaged (package_root is None):
//       1. dependency table (populated at init)
//       2. direct filesystem via abs_path
//       3. error
//   - Desktop packaged (package_root is Some):
//       1. dependency table
//       2. package map directory for the crate, or package_root/dep_path if unmapped
//       3. error
//   - iOS/tvOS (always packaged, package_root = "makepad"):
//       1. dependency table
//       2. apple bundle: NSBundle.resourcePath / package_root / dep_path
//       3. error
//   - Android (always packaged, package_root = "makepad"):
//       1. dependency table (get_dependency calls JNI asset manager)
//       2. error
//   - Wasm (always packaged, package_root = ""):
//       1. dependency table (may have pre-loaded deps)
//       2. HTTP fetch via web_url (async)
//       3. error
// ---------------------------------------------------------------------------

/// An unpackaged native build reads a crate's resources from the directory that crate was built
/// in (its `CARGO_MANIFEST_DIR`, fixed at compile time). A binary whose tree was moved or renamed
/// after the build finds none of them, and its fonts, icons and images are blank without a word:
/// that is said here, once per crate, naming the directory. `abs_path` is the crate directory
/// joined with the file part of `dependency_path` (`crate/file`).
#[cfg(not(target_arch = "wasm32"))]
fn report_missing_crate_dir(reported: &mut Vec<String>, abs_path: &str, dependency_path: Option<&str>) {
    let Some((crate_name, file)) = dependency_path.and_then(|path| path.split_once('/')) else { return };
    let Some(dir) = abs_path.strip_suffix(file).and_then(|dir| dir.strip_suffix('/')) else { return };
    if reported.iter().any(|name| name == crate_name) || std::path::Path::new(dir).is_dir() {
        return;
    }
    reported.push(crate_name.to_string());
    crate::error!(
        "resources of {crate_name} are read from {dir}, which does not exist: this binary was built in a tree that has moved since; rebuild it where it runs"
    );
}

/// Load a file directly from the filesystem (desktop/mobile only, not wasm).
#[cfg(not(target_arch = "wasm32"))]
fn load_file_direct(abs_path: &str) -> Option<Result<Rc<Vec<u8>>, String>> {
    let mut file = File::open(abs_path).ok()?;
    let mut data = Vec::new();
    match file.read_to_end(&mut data) {
        Ok(_) => Some(Ok(Rc::new(data))),
        Err(e) => Some(Err(format!("Failed to read file: {}", e))),
    }
}

#[cfg(target_arch = "wasm32")]
fn web_resource_request_path(cx: &Cx, dep_path: &str) -> String {
    // Embedded resources use crate-relative keys, not deployment URLs. Resolve
    // that identity before adding the page directory for a network fallback.
    if crate::os::web::web_embed::embedded().is_some_and(|embed| embed.get(dep_path).is_some()) {
        return dep_path.to_string();
    }
    let mut base_path = String::new();
    if let crate::cx::OsType::Web(params) = &cx.os_type {
        base_path = web_resource_base_path(&params.pathname);
    }
    if base_path.is_empty() {
        dep_path.to_string()
    } else {
        format!(
            "{}/{}",
            base_path.trim_end_matches('/'),
            dep_path.trim_start_matches('/')
        )
    }
}

#[cfg(any(test, target_arch = "wasm32"))]
fn web_resource_base_path(pathname: &str) -> String {
    let pathname = pathname.trim_end_matches('/');
    if pathname.is_empty() {
        return String::new();
    }

    let last_segment = pathname.rsplit('/').next().unwrap_or_default();
    let base_path = if last_segment.contains('.') {
        pathname.rsplit_once('/').map_or("", |(base, _)| base)
    } else {
        pathname
    };
    base_path.trim_start_matches('/').to_string()
}

fn register_crate_resource_parts(
    vm: &mut ScriptVm,
    res_type: ScriptHandleType,
    crate_part: &str,
    file_path: &str,
) -> ScriptValue {
    let Some((abs_path, dependency_path, web_url)) =
        resolve_crate_resource_paths(vm, crate_part, file_path)
    else {
        return NIL;
    };
    let heap_key = vm.heap_key();
    let cx = vm.host.cx_mut();
    if let Some(existing) = cx
        .script_data
        .resources
        .get_handle_by_abs_path(heap_key, &abs_path)
    {
        return existing.into();
    }

    let handle_gc = CxScriptResourceGc {
        resources: cx.script_data.resources.resources.clone(),
        handles_by_abs_path: cx.script_data.resources.handles_by_abs_path.clone(),
        handle: ScriptHandle::ZERO,
        heap_key,
    };
    let handle = vm.heap_mut().new_handle(res_type, Box::new(handle_gc));
    let cx = vm.host.cx_mut();

    if cx
        .script_data
        .resources
        .attach_handle_for_path(heap_key, &abs_path, handle)
    {
        return handle.into();
    }

    cx.script_data.resources.insert_resource(
        heap_key,
        CxScriptResource {
            abs_path,
            dependency_path,
            web_url,
            data: CxScriptResourceData::NotLoaded,
            handles: vec![(heap_key, handle)],
        },
    );
    handle.into()
}

/// Register a stable logical `crate_name/path` without evaluating a second
/// script branch. FontPolicy uses this to turn only its selected members into
/// resource handles.
pub fn register_crate_resource_path(vm: &mut ScriptVm, logical_path: &str) -> ScriptValue {
    let Some((crate_part, file_path)) = logical_path.split_once('/') else {
        return NIL;
    };
    let res_type = vm.handle_type(id_lut!(res));
    register_crate_resource_parts(vm, res_type, crate_part, file_path)
}

/// The absolute path a stable logical `crate_name/path` resolves to, as a
/// `crate_resource("crate_name:path")` member would name it. Registers
/// nothing: makepad-draw matches font family members with it.
pub fn crate_resource_abs_path(vm: &mut ScriptVm, logical_path: &str) -> Option<String> {
    let (crate_part, file_path) = logical_path.split_once('/')?;
    resolve_crate_resource_paths(vm, crate_part, file_path).map(|(abs_path, _, _)| abs_path)
}

/// The web's load of a resource once its web URL is known: the dependency table first (the
/// package's files, or the ones the page provided in hand with `ToWasmProvideDependency`), else
/// a fetch of the URL. In an offline peer sandbox (`ToWasmPeerResourceMode`, `connect-src 'none'`)
/// a miss fails at once (a lazy font the bundle left out, `NotoColorEmoji.ttf`), so no fetch is
/// ever started. Returns the URL to fetch, if any; the resource is then `Loading`.
#[cfg(any(target_arch = "wasm32", test))]
fn web_resource_load_step(
    cx: &Cx,
    res: &mut CxScriptResource,
    offline_resources_only: bool,
    is_packaged: bool,
) -> Option<String> {
    if let Some(dep_path) = res.dependency_path.as_deref() {
        if let Ok(data) = cx.get_dependency(dep_path) {
            res.data = CxScriptResourceData::Loaded(data);
            return None;
        }
    }
    if offline_resources_only {
        res.data = CxScriptResourceData::Error("resource not in peer bundle".into());
        return None;
    }
    if let Some(url) = res.web_url.clone() {
        res.data = CxScriptResourceData::Loading;
        Some(url)
    } else {
        res.data = CxScriptResourceData::Error(format!(
            "Failed to load resource: {} (dep: {:?}, packaged: {})",
            res.abs_path, res.dependency_path, is_packaged,
        ));
        None
    }
}

fn font_policy_declares_path(font_set: crate::FontSet, dependency_path: Option<&str>) -> bool {
    let Some(dependency_path) = dependency_path else {
        return false;
    };
    font_set.policy().declares_asset_path(dependency_path)
}

impl Cx {
    fn load_script_resource_impl(
        &mut self,
        path: &str,
        #[cfg(target_arch = "wasm32")] crate_manifests: &HashMap<String, String>,
    ) {
        // On wasm, skip loading if we haven't received ToWasmInit yet (os_type is Unknown).
        #[cfg(target_arch = "wasm32")]
        if matches!(self.os_type(), crate::cx::OsType::Unknown) {
            return;
        }

        let is_packaged = self.package_root.is_some();

        #[cfg(target_arch = "wasm32")]
        let pending_http: Option<(LiveId, String)>;

        {
            let mut resources = self.script_data.resources.resources.borrow_mut();
            let Some(res) = resources.iter_mut().find(|res| res.abs_path == path) else {
                return;
            };

            if !matches!(res.data, CxScriptResourceData::NotLoaded) {
                return;
            }
            // Every path below leaves NotLoaded (Loaded, Loading or Error).
            self.script_data.resources.bump_generation();

            #[cfg(target_arch = "wasm32")]
            if res.dependency_path.is_none() {
                if let Some(dep_path) = resolve_dependency_path_from_manifests(
                    &res.abs_path,
                    None,
                    None,
                    crate_manifests,
                ) {
                    res.dependency_path = Some(dep_path);
                }
            }

            #[cfg(target_arch = "wasm32")]
            if let Some(dep_path) = res.dependency_path.as_deref() {
                res.web_url = Some(format!("/{}", web_resource_request_path(self, dep_path)));
            } else {
                res.web_url = None;
            }

            #[cfg(target_arch = "wasm32")]
            {
                pending_http = web_resource_load_step(self, res, self.os.offline_resources_only, is_packaged)
                    .map(|url| (LiveId::unique(), url));
            }

            #[cfg(not(target_arch = "wasm32"))]
            if let Some(dep_path) = res.dependency_path.as_deref() {
                if let Ok(data) = self.get_dependency(dep_path) {
                    res.data = CxScriptResourceData::Loaded(data);
                    return;
                }
            }

            #[cfg(not(target_arch = "wasm32"))]
            {
                // A crate resource already carries its resolved file path. Android reads APK
                // assets through get_dependency above. Raw file resources require an unpackaged app.
                if !is_packaged || (!cfg!(target_os = "android") && res.dependency_path.is_some()) {
                    if let Some(result) = load_file_direct(&res.abs_path) {
                        res.data = match result {
                            Ok(data) => CxScriptResourceData::Loaded(data),
                            Err(e) => CxScriptResourceData::Error(e),
                        };
                        return;
                    }
                }
            }

            #[cfg(not(target_arch = "wasm32"))]
            {
                if !is_packaged {
                    report_missing_crate_dir(&mut self.script_data.resources.missing_crate_dirs, &res.abs_path, res.dependency_path.as_deref());
                }
                res.data = CxScriptResourceData::Error(format!(
                    "Failed to load resource: {} (dep: {:?}, packaged: {})",
                    res.abs_path, res.dependency_path, is_packaged,
                ));
            }
        }

        #[cfg(target_arch = "wasm32")]
        if let Some((request_id, url)) = pending_http {
            self.script_data
                .resources
                .http_resources
                .push(CxScriptHttpResource { request_id, abs_path: path.to_string() });
            // This fetches the app's own package file, which a restricted isolate's draw can need too,
            // so it skips the guard that `http_request` applies to guest requests.
            if let Err(err) = self.net.http_start(request_id, HttpRequest::new(url, Default::default())) {
                crate::error!("http_request failed for {}: {}", request_id.0, err);
            }
        }
    }

    /// A file the page provided in hand (`ToWasmProvideDependency`): it joins the dependency
    /// table, and every resource already registered under its path holds its bytes (and redraws).
    /// True if one did.
    #[cfg(any(target_arch = "wasm32", test))]
    pub(crate) fn provide_peer_dependency(&mut self, path: &str, data: Rc<Vec<u8>>) -> bool {
        self.provide_dependency(path, data.clone());
        let mut updated = false;
        for res in self.script_data.resources.resources.borrow_mut().iter_mut() {
            if res.dependency_path.as_deref() == Some(path) {
                res.data = CxScriptResourceData::Loaded(data.clone());
                updated = true;
            }
        }
        if updated {
            self.script_data.resources.bump_generation();
            self.redraw_all();
        }
        updated
    }

    pub fn load_script_resource(&mut self, heap_key: usize, handle: ScriptHandle) {
        let Some(path) = self.get_resource_abs_path(heap_key, handle) else { return };
        self.load_script_resource_by_path(&path);
    }

    /// Load a resource whose identity was resolved in its owning script heap.
    pub fn load_script_resource_by_path(&mut self, path: &str) {
        #[cfg(target_arch = "wasm32")]
        let crate_manifests = self.script_data.crate_manifests.snapshot();

        self.load_script_resource_impl(
            path,
            #[cfg(target_arch = "wasm32")]
            &crate_manifests,
        );
    }

    /// Load all script resources that are still pending.
    ///
    /// Each platform uses a different loading strategy:
    /// - Desktop unpackaged: dependency table, then direct filesystem
    /// - Desktop packaged: dependency table, then package_root-relative file
    /// - iOS/tvOS: dependency table, then apple bundle
    /// - Android: dependency table only (JNI asset manager is inside get_dependency)
    /// - Wasm: dependency table, then async HTTP fetch
    pub fn load_all_script_resources(&mut self) {
        // On wasm, skip loading if we haven't received ToWasmInit yet (os_type is Unknown).
        #[cfg(target_arch = "wasm32")]
        if matches!(self.os_type(), crate::cx::OsType::Unknown) {
            return;
        }

        // On wasm, resolve web_url for resources that don't have one yet.
        #[cfg(target_arch = "wasm32")]
        let crate_manifests = self.script_data.crate_manifests.snapshot();

        let font_set = self.font_set();
        let paths = {
            let resources = self.script_data.resources.resources.borrow();
            resources
                .iter()
                .filter(|resource| {
                    !font_policy_declares_path(font_set, resource.dependency_path.as_deref())
                })
                .map(|res| res.abs_path.clone())
                .collect::<Vec<_>>()
        };

        let _mp_t0 = self.seconds_since_app_start();
        let _mp_n = paths.len();
        for path in paths {
            self.load_script_resource_impl(
                &path,
                #[cfg(target_arch = "wasm32")]
                &crate_manifests,
            );
        }
        if crate::startup_trace_enabled() {
            let bytes: usize = self
                .script_data
                .resources
                .resources
                .borrow()
                .iter()
                .filter_map(|r| match &r.data {
                    CxScriptResourceData::Loaded(d) => Some(d.len()),
                    _ => None,
                })
                .sum();
            crate::startup_trace(&format!(
                "load_all_script_resources ({} files, {:.2} MB, {:.2} ms)",
                _mp_n,
                bytes as f64 / (1024.0 * 1024.0),
                (self.seconds_since_app_start() - _mp_t0).max(0.0) * 1000.0
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{font_policy_declares_path, web_resource_base_path};

    #[test]
    fn windows_built_manifest_paths_resolve_to_web_dependency_paths() {
        use super::{normalize_manifest_join, resolve_dependency_path_from_manifests};
        use std::collections::HashMap;
        // A wasm app built on Windows: every manifest is a `\` path.
        let widgets = r"C:\dev\makepad\widgets";
        let mut manifests = HashMap::new();
        manifests.insert("makepad_widgets".to_string(), widgets.to_string());
        manifests.insert("makepad_draw".to_string(), r"C:\dev\makepad\draw".to_string());
        manifests.insert("my_app".to_string(), r"C:\dev\app".to_string());

        let abs = normalize_manifest_join(widgets, "resources/IBMPlexSans-Text.ttf").unwrap();
        assert_eq!(abs, "C:/dev/makepad/widgets/resources/IBMPlexSans-Text.ttf");
        assert_eq!(
            resolve_dependency_path_from_manifests(&abs, Some("makepad_widgets"), Some(widgets), &manifests)
                .as_deref(),
            Some("makepad_widgets/resources/IBMPlexSans-Text.ttf")
        );

        // `..` out of one crate lands in another; mixed separators still match.
        let abs = normalize_manifest_join(r"C:\dev\makepad\widgets\core", "../../draw/resources/icons/back.svg").unwrap();
        assert_eq!(
            resolve_dependency_path_from_manifests(&abs, None, None, &manifests).as_deref(),
            Some("makepad_draw/resources/icons/back.svg")
        );

        // Unix-built manifests behave as before.
        let mut manifests = HashMap::new();
        manifests.insert("my_app".to_string(), "/home/me/app".to_string());
        let abs = normalize_manifest_join("/home/me/app", "resources/logo.svg").unwrap();
        assert_eq!(
            resolve_dependency_path_from_manifests(&abs, None, None, &manifests).as_deref(),
            Some("my_app/resources/logo.svg")
        );
    }

    #[test]
    fn heap_local_resource_handles_do_not_alias_font_bytes_or_http_responses() {
        use super::*;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let handle = ScriptHandle::ZERO;
        for (heap, path, bytes) in [(1, "test://icon.svg", b"<svg>".to_vec()), (2, "test://font.ttf", b"font".to_vec())] {
            cx.script_data.resources.insert_resource(heap, CxScriptResource {
                abs_path: path.into(), dependency_path: None, web_url: None,
                data: CxScriptResourceData::Loaded(Rc::new(bytes)), handles: vec![(heap, handle)],
            });
        }
        let path = cx.script_data.resources.path_for_handle(2, handle).unwrap();
        assert_eq!(cx.get_resource_font_bytes_by_path(&path).unwrap().as_slice(), b"font");
        let request_id = LiveId::unique();
        cx.script_data.resources.http_resources.push(CxScriptHttpResource { request_id, abs_path: path });
        assert!(cx.script_data.resources.handle_http_response(request_id, b"new font".to_vec()));
        assert_eq!(cx.get_resource_font_bytes_by_path("test://font.ttf").unwrap().as_slice(), b"new font");
        assert_eq!(cx.get_resource_font_bytes_by_path("test://icon.svg").unwrap().as_slice(), b"<svg>");
    }

    #[test]
    fn equal_handle_values_in_two_heaps_name_their_own_resources() {
        use super::*;
        // Two isolates mint handle value ZERO for different files: the host's
        // speaker icon and a module's alarm glyph. Each heap gets its own bytes.
        let cx = Cx::new(Box::new(|_, _| {}));
        let handle = ScriptHandle::ZERO;
        for (heap, path, bytes) in [(1, "apps/wm/resources/icons/volume-0.svg", b"<svg speaker>".to_vec()), (2, "apps/clock/resources/icons/alarm.svg", b"<svg bell>".to_vec())] {
            cx.script_data.resources.insert_resource(heap, CxScriptResource {
                abs_path: path.into(), dependency_path: None, web_url: None,
                data: CxScriptResourceData::Loaded(Rc::new(bytes)), handles: vec![(heap, handle)],
            });
        }
        assert_eq!(cx.get_resource(1, handle).unwrap().as_slice(), b"<svg speaker>");
        assert_eq!(cx.get_resource(2, handle).unwrap().as_slice(), b"<svg bell>");
        assert_eq!(cx.get_resource_abs_path(2, handle).as_deref(), Some("apps/clock/resources/icons/alarm.svg"));
        assert!(cx.get_resource(3, handle).is_none(), "a heap that never registered it sees nothing");
        // The same file from a third heap shares the entry, still by pair.
        assert!(cx.script_data.resources.attach_handle_for_path(3, "apps/clock/resources/icons/alarm.svg", handle));
        assert_eq!(cx.get_resource(3, handle).unwrap().as_slice(), b"<svg bell>");
    }

    #[test]
    fn collecting_a_heap_keeps_other_heaps_equal_resource_handles() {
        use super::*;
        let resources = CxScriptResources::default();
        let handle = ScriptHandle::ZERO;
        for (heap, path) in [(1, "icon.svg"), (2, "font.ttf")] {
            resources.insert_resource(heap, CxScriptResource {
                abs_path: path.into(), dependency_path: None, web_url: None,
                data: CxScriptResourceData::NotLoaded, handles: vec![(heap, handle)],
            });
        }
        resources.attach_handle_for_path(3, "font.ttf", handle);
        let mut gc = CxScriptResourceGc {
            resources: resources.resources.clone(), handles_by_abs_path: resources.handles_by_abs_path.clone(),
            heap_key: 1, handle,
        };
        gc.gc();
        assert_eq!(resources.resources.borrow().len(), 1);
        assert_eq!(resources.path_for_handle(2, handle).as_deref(), Some("font.ttf"));
        resources.gc_heaps(&[2]);
        assert_eq!(resources.resources.borrow().len(), 1);
        assert_eq!(resources.path_for_handle(3, handle).as_deref(), Some("font.ttf"));
        resources.gc_heaps(&[3]);
        assert!(resources.resources.borrow().is_empty());
    }

    /// A peer-shipped app's page provides its fonts and icons in hand before `ToWasmInit`
    /// (`ToWasmProvideDependency`) and turns on offline mode (`ToWasmPeerResourceMode`): the
    /// bundled files load from the dependency table, and a lazy font the bundle left out
    /// fails at once. No resource starts a fetch (`http_start` takes only what the load step
    /// returns), so nothing trips the frame's `connect-src 'none'`.
    #[test]
    fn provide_dependency_before_init_resolves_resources_with_zero_http_fetch() {
        use super::*;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let font = "makepad_widgets/resources/IBMPlexSans-Text.ttf";
        let icon = "makepad_widgets/resources/icons/search.svg";
        let emoji = "makepad_widgets/resources/NotoColorEmoji.ttf";
        // Before init nothing is registered yet: the files only join the dependency table.
        assert!(!cx.provide_peer_dependency(font, Rc::new(b"ttf".to_vec())));
        assert!(!cx.provide_peer_dependency(icon, Rc::new(b"<svg/>".to_vec())));
        // The app's `crate_resource`s register as they do on the web: a dependency path and a URL.
        for (heap, dep) in [(1, font), (2, icon), (3, emoji)] {
            cx.script_data.resources.insert_resource(heap, CxScriptResource {
                abs_path: format!("/src/{dep}"), dependency_path: Some(dep.into()), web_url: Some(format!("/{dep}")),
                data: CxScriptResourceData::NotLoaded, handles: vec![(heap, ScriptHandle::ZERO)],
            });
        }
        let mut fetches = Vec::new();
        for res in cx.script_data.resources.resources.borrow_mut().iter_mut() {
            fetches.extend(web_resource_load_step(&cx, res, true, false));
        }
        assert!(fetches.is_empty(), "offline peer mode fetched {fetches:?}");
        assert!(cx.script_data.resources.http_resources.is_empty());
        let data_of = |cx: &Cx, dep: &str| {
            let resources = cx.script_data.resources.resources.borrow();
            resources.iter().find(|r| r.dependency_path.as_deref() == Some(dep)).unwrap().data.clone()
        };
        assert!(matches!(data_of(&cx, font), CxScriptResourceData::Loaded(d) if d.as_slice() == b"ttf"));
        assert!(matches!(data_of(&cx, icon), CxScriptResourceData::Loaded(d) if d.as_slice() == b"<svg/>"));
        assert!(matches!(data_of(&cx, emoji), CxScriptResourceData::Error(e) if e == "resource not in peer bundle"));
        assert_eq!(cx.get_dependency(font).unwrap().as_slice(), b"ttf");
        assert!(cx.get_dependency(emoji).is_err());

        // Without offline mode the same miss fetches its URL: the mode is what keeps it home.
        let mut online = CxScriptResource {
            abs_path: "/src/emoji".into(), dependency_path: Some(emoji.into()), web_url: Some(format!("/{emoji}")),
            data: CxScriptResourceData::NotLoaded, handles: vec![(4, ScriptHandle::ZERO)],
        };
        assert_eq!(web_resource_load_step(&cx, &mut online, false, false), Some(format!("/{emoji}")));
        assert!(matches!(online.data, CxScriptResourceData::Loading));

        // A file provided after registration reaches the resource that failed, and redraws.
        let generation = cx.script_data.resources.generation.get();
        assert!(cx.provide_peer_dependency(emoji, Rc::new(b"emoji".to_vec())));
        assert_ne!(cx.script_data.resources.generation.get(), generation);
        assert!(matches!(data_of(&cx, emoji), CxScriptResourceData::Loaded(d) if d.as_slice() == b"emoji"));
    }

    #[test]
    fn eager_resource_loading_defers_the_selected_font_policy() {
        assert!(font_policy_declares_path(
            crate::FontSet::Latin,
            Some("makepad_widgets/resources/IBMPlexSans-Text.ttf")
        ));
        assert!(font_policy_declares_path(
            crate::FontSet::Latin,
            Some("makepad_widgets/resources/LXGWWenKaiRegular.ttf")
        ));
        assert!(font_policy_declares_path(
            crate::FontSet::International,
            Some("makepad_widgets/resources/LXGWWenKaiRegular.ttf")
        ));
    }

    #[test]
    fn derives_web_resource_base_path_from_browser_pathname() {
        assert_eq!(web_resource_base_path("/"), "");
        assert_eq!(web_resource_base_path("/index.html"), "");
        assert_eq!(
            web_resource_base_path("/makepad-example-splash/"),
            "makepad-example-splash"
        );
        assert_eq!(
            web_resource_base_path("/makepad-example-splash/index.html"),
            "makepad-example-splash"
        );
        assert_eq!(
            web_resource_base_path("/examples/splash/index.html"),
            "examples/splash"
        );
    }

    /// `crate_resource` of a crate the VM does not know is an error that names the crate and the
    /// path asked for, not a nil: an app's GPU guard test's face was nil without a word, its font
    /// family empty, and the test failed on an index far from the cause.
    #[test]
    fn a_resource_of_a_crate_the_vm_does_not_know_is_an_error() {
        use super::*;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script::script_mod(vm);
            // collected, not logged, so the test reads them
            vm.capture_errors();
            let unknown = vm.eval(script! { use mod.res.* crate_resource("no_such_crate:Cargo.toml") });
            assert!(unknown.as_handle().is_none(), "{unknown:?}");
            let errors = vm.take_errors();
            assert!(
                errors.len() == 1 && errors[0].contains("no_such_crate:Cargo.toml") && errors[0].contains("knows no crate no_such_crate"),
                "{errors:?}"
            );
            // Once the crate is named, the same call is its resource.
            vm.register_crate_manifest("no_such_crate", env!("CARGO_MANIFEST_DIR"));
            let known = vm.eval(script! { use mod.res.* crate_resource("no_such_crate:Cargo.toml") });
            assert!(known.as_handle().is_some(), "{known:?}");
            assert!(vm.take_errors().is_empty());
            vm.stop_capturing_errors();
        });
    }

    /// A crate whose build directory is gone is said once, whatever else of it fails to load;
    /// a crate whose directory exists (a file of it is missing) is not.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_crate_built_in_a_moved_tree_is_said_once() {
        use super::report_missing_crate_dir;
        let mut reported = Vec::new();
        let gone = "/nonexistent-moved-tree/widgets";
        report_missing_crate_dir(&mut reported, &format!("{gone}/resources/font.ttf"), Some("makepad_widgets/resources/font.ttf"));
        report_missing_crate_dir(&mut reported, &format!("{gone}/resources/icon.svg"), Some("makepad_widgets/resources/icon.svg"));
        assert_eq!(reported, ["makepad_widgets"]);
        let here = env!("CARGO_MANIFEST_DIR");
        report_missing_crate_dir(&mut reported, &format!("{here}/resources/missing.ttf"), Some("makepad_platform/resources/missing.ttf"));
        assert_eq!(reported, ["makepad_widgets"]);
    }
}

pub struct CxScriptResourceGc {
    pub resources: Rc<RefCell<Vec<CxScriptResource>>>,
    pub handles_by_abs_path: Rc<RefCell<HashMap<(usize, String), ScriptHandle>>>,
    pub handle: ScriptHandle,
    /// Heap identity of the VM this handle was minted in — the Gc must only
    /// detach ITS heap's handle/cache entry, never the whole shared entry.
    pub heap_key: usize,
}

/// Keep only references still owned by a living heap, grouped by resource
/// path so equal local handles in different heaps cannot delete each other.
fn prune_resource_handles(
    resources: &mut Vec<CxScriptResource>,
    handles: &HashMap<(usize, String), ScriptHandle>,
) {
    let mut live: HashMap<&str, Vec<(usize, ScriptHandle)>> = HashMap::new();
    for ((heap, path), handle) in handles {
        live.entry(path.as_str()).or_default().push((*heap, *handle));
    }
    resources.retain_mut(|resource| {
        let Some(owners) = live.get(resource.abs_path.as_str()) else { return false };
        resource.handles.retain(|handle| owners.contains(handle));
        !resource.handles.is_empty()
    });
}

impl ScriptHandleGc for CxScriptResourceGc {
    fn gc(&mut self) {
        // The numeric handle is only meaningful in its owning heap. Removing
        // every matching number can erase another isolate's fonts or icons.
        let mut handles = self.handles_by_abs_path.borrow_mut();
        handles.retain(|(heap, _), handle| *heap != self.heap_key || *handle != self.handle);
        prune_resource_handles(&mut self.resources.borrow_mut(), &handles);
    }

    fn set_handle(&mut self, handle: ScriptHandle) {
        self.handle = handle
    }
}

// ---------------------------------------------------------------------------
// Crate path resolution
// ---------------------------------------------------------------------------

/// Parses a crate path like "self:resources/file.jpg" or "other_crate:path/file.ext"
/// Returns (crate_part, file_path)
fn parse_crate_path(path: &str) -> Option<(&str, &str)> {
    let mut split = path.splitn(2, ':');
    let crate_part = split.next()?;
    let file_path = split.next()?;
    Some((crate_part, file_path))
}

/// Accept both `self:path` and `self://path` syntax.
fn strip_crate_resource_leading_slashes(file_path: &str) -> &str {
    file_path.trim_start_matches('/')
}

fn normalize_dependency_file_path(path: &str) -> Option<String> {
    let mut stack: Vec<&str> = Vec::new();
    let normalized = path.replace('\\', "/");
    for part in normalized.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if stack.pop().is_none() {
                    return None;
                }
            }
            other => stack.push(other),
        }
    }
    Some(stack.join("/"))
}

/// Manifest directories are the build host's `CARGO_MANIFEST_DIR`, so a wasm
/// app built on Windows carries `C:\...` paths, and wasm32's `Path` splits
/// only on `/`: a whole Windows directory would be one component and never a
/// prefix of a resource path. Separators are unified before any component work.
#[cfg(any(test, target_arch = "wasm32"))]
fn normalize_path(path: &str) -> Option<PathBuf> {
    let path = path.replace('\\', "/");
    let mut out = PathBuf::new();
    for comp in Path::new(&path).components() {
        match comp {
            std::path::Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            std::path::Component::RootDir => out.push(comp.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            std::path::Component::Normal(part) => out.push(part),
        }
    }
    Some(out)
}

#[cfg(any(test, target_arch = "wasm32"))]
fn normalize_manifest_relative_path(path: &Path) -> Option<String> {
    normalize_dependency_file_path(&path.to_string_lossy())
}

/// Joins a manifest directory and a crate-relative file into a normalized
/// `/`-separated path.
#[cfg(any(test, target_arch = "wasm32"))]
fn normalize_manifest_join(manifest_path: &str, file_path: &str) -> Option<String> {
    let joined = Path::new(manifest_path).join(file_path);
    // A Windows host's PathBuf joins with `\` again; the dependency paths
    // compared against this are `/`-separated wherever it runs.
    normalize_path(&joined.to_string_lossy()).map(|path| path.to_string_lossy().replace('\\', "/"))
}

#[cfg(any(test, target_arch = "wasm32"))]
fn resolve_dependency_path_from_manifests(
    abs_path: &str,
    default_crate_name: Option<&str>,
    default_manifest_path: Option<&str>,
    manifests: &HashMap<String, String>,
) -> Option<String> {
    let abs_norm = normalize_path(abs_path)?;
    let mut best: Option<(usize, String)> = None;

    let mut candidates = Vec::<(String, String)>::new();
    if let (Some(crate_name), Some(manifest_path)) = (default_crate_name, default_manifest_path) {
        candidates.push((crate_name.to_string(), manifest_path.to_string()));
    }
    for (crate_name, manifest_path) in manifests {
        candidates.push((crate_name.clone(), manifest_path.clone()));
    }

    for (crate_name, manifest_path) in candidates {
        let Some(manifest_norm) = normalize_path(&manifest_path) else {
            continue;
        };
        let Ok(rel) = abs_norm.strip_prefix(&manifest_norm) else {
            continue;
        };
        let Some(rel_norm) = normalize_manifest_relative_path(rel) else {
            continue;
        };
        let dep_path = format!("{}/{}", crate_name, rel_norm);
        let manifest_len = manifest_norm.to_string_lossy().len();
        match &best {
            Some((best_len, _)) if *best_len >= manifest_len => {}
            _ => best = Some((manifest_len, dep_path)),
        }
    }

    best.map(|(_, dep_path)| dep_path)
}

// ---------------------------------------------------------------------------
// Crate resource path resolution (wasm vs native)
// ---------------------------------------------------------------------------

/// On wasm, resolve crate resource paths and compute the web_url for HTTP fetching.
/// The abs_path uses normalized Path joining to handle .. segments correctly.
#[cfg(target_arch = "wasm32")]
fn resolve_crate_resource_paths(
    vm: &mut ScriptVm,
    crate_part: &str,
    file_path: &str,
) -> Option<(String, Option<String>, Option<String>)> {
    let file_path = strip_crate_resource_leading_slashes(file_path);
    let manifests = vm.crate_manifests();
    let (abs_path, default_crate_name, default_manifest_path) = if crate_part == "self" {
        let (cargo_manifest_path, module_path) = vm.body_module(vm.trap_ip().body)?;
        let abs_path = normalize_manifest_join(&cargo_manifest_path, file_path)
            .unwrap_or_else(|| {
                let mut fallback = cargo_manifest_path.clone();
                fallback.push('/');
                fallback.push_str(file_path);
                fallback
            });
        let crate_name = module_path
            .split("::")
            .next()
            .unwrap_or("")
            .replace('-', "_");
        (
            abs_path,
            Some(crate_name),
            Some(cargo_manifest_path),
        )
    } else {
        let crate_name = crate_part.replace('-', "_");
        let manifest_path = manifests.get(&crate_name)?.clone();
        let abs_path = normalize_manifest_join(&manifest_path, file_path)
            .unwrap_or_else(|| {
                let mut fallback = manifest_path.clone();
                fallback.push('/');
                fallback.push_str(file_path);
                fallback
            });
        (abs_path, Some(crate_name), Some(manifest_path))
    };

    let dependency_path = resolve_dependency_path_from_manifests(
        &abs_path,
        default_crate_name.as_deref(),
        default_manifest_path.as_deref(),
        &manifests,
    );
    let web_url = dependency_path.as_ref().map(|path| format!("/{}", path));
    if web_url.is_none() {
        crate::log!(
            "crate_resource_unmapped crate_part={} file_path={} abs_path={}",
            crate_part,
            file_path,
            abs_path
        );
    }
    Some((abs_path, dependency_path, web_url))
}

/// On native platforms, resolve crate resource paths.
/// Returns (abs_path, dependency_path). web_url is always None on native.
#[cfg(not(target_arch = "wasm32"))]
fn resolve_crate_resource_paths(
    vm: &mut ScriptVm,
    crate_part: &str,
    file_path: &str,
) -> Option<(String, Option<String>, Option<String>)> {
    let file_path = strip_crate_resource_leading_slashes(file_path);
    let (manifest, crate_name) = if crate_part == "self" {
        let (manifest, module) = vm.body_module(vm.trap_ip().body)?;
        (manifest, module.split("::").next()?.replace('-', "_"))
    } else {
        let name = crate_part.replace('-', "_");
        (vm.crate_manifest(&name)?, name)
    };
    let dependency_path = normalize_dependency_file_path(file_path)
        .map(|file| format!("{crate_name}/{file}"));
    let cx = vm.cx();
    let abs_path = if let Some(root) = &cx.package_root {
        crate::os::cx_native::packaged_resource_path(&cx.package_paths, root, dependency_path.as_deref()?)?
            .to_str()?.to_owned()
    } else {
        format!("{manifest}/{file_path}")
    };
    Some((abs_path, dependency_path, None))
}

fn script_value_to_u8_bytes(vm: &mut ScriptVm, value: ScriptValue) -> Option<Vec<u8>> {
    if let Some(array) = value.as_array() {
        if let Some(data) = vm.heap().array_u8(array) {
            return Some(data.to_vec());
        }
    }
    None
}

pub fn script_mod(vm: &mut ScriptVm) {
    let res = new_loader(vm);
    vm.set_value_def(vm.modules(), id!(res), res);
}

fn local_resources_allowed(vm: &mut ScriptVm) -> bool {
    use makepad_script_std::HostGrants;
    let std = &vm.cx().script_data.std;
    if std.has_grant(HostGrants::LOCAL_RESOURCES) {
        return true;
    }
    if !std.scoped_grants().contains(HostGrants::LOCAL_RESOURCES) {
        return false;
    }
    vm.body_module(vm.trap_ip().body).is_some_and(|(manifest, _)| !manifest.is_empty())
}

/// Construct the host's loader in this heap without publishing it as a module.
pub fn new_loader(vm: &mut ScriptVm) -> ScriptObject {
    let res = vm.heap_mut().new_with_proto(id!(res).into());
    let res_type = vm.new_handle_type(id_lut!(res));

    // Get the path of the resource
    vm.set_handle_getter(res_type, |vm, pself, prop| {
        // Where a resource lives and what it holds are local file access. A guest that may not
        // load local resources still draws a handle it was given, but cannot read its location,
        // its bytes, or a load error naming its path.
        if (prop == id!(path) || prop == id!(data) || prop == id!(error)) && !local_resources_allowed(vm) {
            return script_err_io!(vm.trap(), "reading a resource's path, data or error needs local resource access");
        }
        if let Some(handle) = pself.as_handle() {
            let heap_key = vm.heap_key();
            let cx = vm.host.cx_mut();
            let resources = cx.script_data.resources.resources.borrow();
            if let Some(res) = resources.iter().find(|v| v.has_handle(heap_key, handle)) {
                match prop {
                    _ if prop == id!(path) => {
                        let path = res.abs_path.clone();
                        drop(resources);
                        return vm
                            .new_string_with(|_vm, s| {
                                s.push_str(&path);
                            })
                            .into();
                    }
                    _ if prop == id!(is_loaded) => {
                        return matches!(res.data, CxScriptResourceData::Loaded(_)).into()
                    }
                    _ if prop == id!(is_error) => {
                        return matches!(res.data, CxScriptResourceData::Error(_)).into()
                    }
                    _ if prop == id!(error) => {
                        if let CxScriptResourceData::Error(ref e) = res.data {
                            let err = e.clone();
                            drop(resources);
                            return vm
                                .new_string_with(|_vm, s| {
                                    s.push_str(&err);
                                })
                                .into();
                        }
                        return NIL;
                    }
                    _ if prop == id!(data) => {
                        if let CxScriptResourceData::Loaded(ref data) = res.data {
                            let data: Vec<u8> = (**data).clone();
                            drop(resources);
                            return vm.heap_mut().new_array_from_vec_u8(data).into();
                        }
                        return NIL;
                    }
                    _ => {}
                }
            }
        }
        script_err_not_found!(vm.trap(), "invalid res prop")
    });

    // res.load_all() - loads all pending resources via the active platform backend
    vm.add_method(
        res,
        id_lut!(load_all_resources),
        script_args_def!(value = NIL),
        move |vm, args| {
            if !local_resources_allowed(vm) {
                return script_err_io!(vm.trap(), "external resources require a host request");
            }
            let value = script_value!(vm, args.value);
            let cx = vm.host.cx_mut();
            cx.load_all_script_resources();
            value
        },
    );

    // res.file("/absolute/path/to/file")
    // Uses an absolute file path directly
    vm.add_method(
        res,
        id_lut!(file_resource),
        script_args_def!(path = NIL),
        move |vm, args| {
            if !local_resources_allowed(vm) {
                return script_err_io!(vm.trap(), "external resources require a host request");
            }
            let path = script_value!(vm, args.path);
            if !path.is_string_like() {
                return script_err_type_mismatch!(vm.trap(), "invalid res arg type");
            }

            if let Some(abs_path) = vm.string_with(path, |_vm, s| s.to_string()) {
                let heap_key = vm.heap_key();
                let cx = vm.host.cx_mut();
                if let Some(existing) = cx
                    .script_data
                    .resources
                    .get_handle_by_abs_path(heap_key, &abs_path)
                {
                    return existing.into();
                }

                let handle_gc = CxScriptResourceGc {
                    resources: cx.script_data.resources.resources.clone(),
                    handles_by_abs_path: cx.script_data.resources.handles_by_abs_path.clone(),
                    handle: ScriptHandle::ZERO,
                    heap_key,
                };
                let handle = vm.heap_mut().new_handle(res_type, Box::new(handle_gc));
                let cx = vm.host.cx_mut();

                // Another heap may already track this path — attach our local
                // handle to the shared entry instead of duplicating it.
                if cx
                    .script_data
                    .resources
                    .attach_handle_for_path(heap_key, &abs_path, handle)
                {
                    return handle.into();
                }

                cx.script_data.resources.insert_resource(
                    heap_key,
                    CxScriptResource {
                        abs_path,
                        dependency_path: None,
                        web_url: None,
                        data: CxScriptResourceData::NotLoaded,
                        handles: vec![(heap_key, handle)],
                    },
                );

                return handle.into();
            }

            script_err_type_mismatch!(vm.trap(), "invalid res arg type")
        },
    );

    // res.crate("self:path/to/file") or res.crate("crate_name:path/to/file")
    // Resolves a crate-relative path to an absolute path
    vm.add_method(
        res,
        id_lut!(crate_resource),
        script_args_def!(path = NIL),
        move |vm, args| {
            if !local_resources_allowed(vm) {
                return script_err_io!(vm.trap(), "external resources require a host request");
            }
            let path = script_value!(vm, args.path);
            if !path.is_string_like() {
                return script_err_type_mismatch!(vm.trap(), "invalid res arg type");
            }

            let path_string = vm.string_with(path, |_vm, s| s.to_string());

            if let Some(path_string) = path_string {
                if let Some((crate_part, file_path)) = parse_crate_path(&path_string) {
                    // A crate this VM was never told about has no directory here: its resource
                    // would be nil without a word, and an empty font family or a blank icon
                    // shows up far from the path that was asked for.
                    if crate_part != "self" && vm.crate_manifest(&crate_part.replace('-', "_")).is_none() {
                        return script_err_not_found!(
                            vm.trap(),
                            "crate_resource(\"{path_string}\"): this VM knows no crate {crate_part} (a crate is named to a VM by a script_mod of its own, or by register_crate_manifest)"
                        );
                    }
                    return register_crate_resource_parts(vm, res_type, crate_part, file_path);
                }
            }

            script_err_type_mismatch!(vm.trap(), "invalid res arg type")
        },
    );

    // res.http_resource("https://example.com/file.svg")
    // Loads a resource from an HTTP URL asynchronously
    vm.add_method(
        res,
        id_lut!(http_resource),
        script_args_def!(url = NIL),
        move |vm, args| {
            let url = script_value!(vm, args.url);
            if !url.is_string_like() {
                return script_err_type_mismatch!(vm.trap(), "invalid res arg type");
            }

            if let Some(url_string) = vm.string_with(url, |_vm, s| s.to_string()) {
                let runtime = match makepad_script_std::net::http_runtime(vm, &url_string) {
                    Ok(runtime) => runtime,
                    Err(error) => return error,
                };
                let heap_key = vm.heap_key();
                let cx = vm.host.cx_mut();
                if let Some(existing) = cx
                    .script_data
                    .resources
                    .get_handle_by_abs_path(heap_key, &url_string)
                {
                    return existing.into();
                }
                let handle_gc = CxScriptResourceGc {
                    resources: cx.script_data.resources.resources.clone(),
                    handles_by_abs_path: cx.script_data.resources.handles_by_abs_path.clone(),
                    handle: ScriptHandle::ZERO,
                    heap_key,
                };
                let handle = vm.heap_mut().new_handle(res_type, Box::new(handle_gc));
                let cx = vm.host.cx_mut();

                if cx
                    .script_data
                    .resources
                    .attach_handle_for_path(heap_key, &url_string, handle)
                {
                    return handle.into();
                }

                let request_id = LiveId::unique();
                if let Err(err) = runtime.http_start(request_id, HttpRequest::new(url_string.clone(), Default::default())) {
                    return script_err_io!(vm.trap(), "http request failed: {err}");
                }

                // Create the resource in Loading state
                cx.script_data.resources.insert_resource(
                    heap_key,
                    CxScriptResource {
                        abs_path: url_string.clone(),
                        dependency_path: None,
                        web_url: None,
                        data: CxScriptResourceData::Loading,
                        handles: vec![(heap_key, handle)],
                    },
                );

                cx.script_data
                    .resources
                    .http_resources
                    .push(CxScriptHttpResource { request_id, abs_path: url_string.clone() });

                return handle.into();
            }

            script_err_type_mismatch!(vm.trap(), "invalid res arg type")
        },
    );

    // res.binary_resource(bytes_u8_array)
    // Creates an in-memory resource directly from bytes.
    vm.add_method(
        res,
        id_lut!(binary_resource),
        script_args_def!(data = NIL),
        move |vm, args| {
            if !local_resources_allowed(vm) {
                return script_err_io!(vm.trap(), "external resources require a host request");
            }
            let data = script_value!(vm, args.data);
            let Some(bytes) = script_value_to_u8_bytes(vm, data) else {
                return script_err_type_mismatch!(
                    vm.trap(),
                    "binary_resource expects a U8 byte array"
                );
            };

            let heap_key = vm.heap_key();
            let cx = vm.host.cx_mut();
            let handle_gc = CxScriptResourceGc {
                resources: cx.script_data.resources.resources.clone(),
                handles_by_abs_path: cx.script_data.resources.handles_by_abs_path.clone(),
                handle: ScriptHandle::ZERO,
                heap_key,
            };
            let handle = vm.heap_mut().new_handle(res_type, Box::new(handle_gc));
            let cx = vm.host.cx_mut();

            cx.script_data.resources.insert_resource(
                heap_key,
                CxScriptResource {
                    abs_path: format!("binary://{}", LiveId::unique().0),
                    dependency_path: None,
                    web_url: None,
                    data: CxScriptResourceData::Loaded(Rc::new(bytes)),
                    handles: vec![(heap_key, handle)],
                },
            );

            handle.into()
        },
    );
    res
}
