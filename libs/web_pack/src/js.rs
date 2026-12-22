//! The platform's web runtime as ONE JavaScript module for a packed app,
//! taken from the source tree at build time (never a copy kept here): the
//! wasm bridge, the accessibility tree (`a11y.js`), the browser host (`web.js`), its WebGPU
//! driver (`web_gpu.js`) and its WebGL backend (`web_gl.js`) concatenated with their imports
//! and exports resolved,
//! minus the marked sections the app does not use (`// @section <name>`
//! ... `// @end <name>` in those files; [`SECTIONS`]), plus the audio
//! worklet as an inline module and the app's start (`start_app`: fetch the
//! wasm, brotli when the host or the browser can decode it, plain
//! otherwise). Not minified: brotli takes the slack, and it stays readable.
//! [`peer_host_js`] is the same runtime for a peer-shipped app: its start
//! (`start_peer_app`) takes the wasm's bytes in hand and nothing in it
//! evaluates strings or reaches the network, threaded or not.

use std::path::Path;

/// The platform's JavaScript, in concatenation order (path from the
/// source root).
pub const RUNTIME_JS: [&str; 5] = ["libs/wasm_bridge/src/wasm_bridge.js", "platform/src/os/web/a11y.js", "platform/src/os/web/web.js", "platform/src/os/web/web_gpu.js", "platform/src/os/web/web_gl.js"];
pub const AUDIO_WORKLET_JS: &str = "platform/src/os/web/audio_worklet.js";
/// The worker a threaded build's threads run in (a classic script: it imports nothing).
pub const WEB_WORKER_JS: &str = "platform/src/os/web/web_worker.js";
/// The constant that carries [`WEB_WORKER_JS`] in a runtime that keeps its threads: its
/// presence is how [`check_exports`] tells threaded glue from single-thread glue.
const WEB_WORKER_SOURCE: &str = "MAKEPAD_WEB_WORKER_SOURCE";

/// Every marked section of the runtime, by what it serves (the manifest's
/// list).
pub const SECTIONS: [&str; 14] = makepad_web_manifest::JS_SECTIONS;

/// The sections a playback-only app (a Stage film) strips: text input and
/// IME, the clipboard, file dialogs and drops, MIDI, XR, websockets, live
/// reload, storage, crash uploads (a static host has no endpoint), browser
/// history, geolocation, the legacy XHR path and permission prompts. Video
/// playback stays, for documents with video layers.
pub const PLAYBACK_JS_STRIPPED: [&str; 13] = [
    "text-input", "clipboard", "file-dialog", "midi", "xr", "websocket", "live-reload", "storage", "crash-upload", "history", "geolocation", "legacy-http", "permissions",
];

/// The sections a single-thread peer-shipped app's host strips ([`peer_host_js`]):
/// it runs on one unshared memory in an opaque-origin sandboxed frame with
/// `connect-src 'none'`, so threads, MIDI, XR, websockets, live reload, crash
/// uploads, browser history, geolocation, the legacy XHR path and permission
/// prompts go. Text input, the clipboard, file dialogs, storage and video
/// playback stay.
pub const PEER_HOST_STRIPPED: &[&str] = &[
    "threads", "midi", "xr", "websocket", "live-reload",
    "crash-upload", "history", "geolocation", "legacy-http", "permissions",
];

/// [`PEER_HOST_STRIPPED`] for a threaded app (one shared memory,
/// [`wasm_uses_shared_memory`]): its threads stay, their worker and the audio
/// worklet run from blobs, and the frame must be cross-origin isolated.
pub const PEER_HOST_THREADED_STRIPPED: &[&str] = &[
    "midi", "xr", "websocket", "live-reload",
    "crash-upload", "history", "geolocation", "legacy-http", "permissions",
];

/// What a peer host strips whatever it is asked: the message bridge's
/// Function-constructor path (`legacy-eval` in `wasm_bridge.js`;
/// `start_peer_app` imports the bridge from a blob), wasm-bindgen's threads
/// and the threads' own HTTP (`fetch` in the worker, which the page's
/// refusal does not reach).
const PEER_HOST_ALWAYS_STRIPPED: [&str; 3] = ["legacy-eval", "bindgen", "worker-http"];

/// Removes the sections named in `strip` (`// @section <name>` through
/// `// @end <name>`, both lines included, with every section inside). Sections
/// nest (`bindgen` inside `threads`). Unbalanced markers are an error: a
/// half-stripped runtime would fail in the browser instead of here.
pub fn strip_sections(source: &str, strip: &[&str], file: &str) -> Result<String, String> {
    let mut out = String::with_capacity(source.len());
    // The open sections, innermost last, each with whether it goes.
    let mut open: Vec<(&str, bool)> = Vec::new();
    for (i, line) in source.lines().enumerate() {
        let t = line.trim();
        let skipping = open.iter().any(|(_, gone)| *gone);
        if let Some(name) = t.strip_prefix("// @section ") {
            let name = name.trim();
            let gone = strip.contains(&name);
            open.push((name, gone));
            if skipping || gone {
                continue;
            }
        } else if let Some(name) = t.strip_prefix("// @end ") {
            let name = name.trim();
            if let Some(at) = open.iter().rposition(|(open_name, _)| *open_name == name) {
                if at + 1 != open.len() {
                    return Err(format!("{file}:{}: section `{name}` ends inside section `{}`", i + 1, open[open.len() - 1].0));
                }
                open.pop();
                if skipping {
                    continue;
                }
            }
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    if let Some((name, _)) = open.last() {
        return Err(format!("{file}: section `{name}` has no `// @end {name}`"));
    }
    Ok(out)
}

/// One ES module out of the runtime's modules: their `import` lines go
/// (they import each other), `export` keywords go (one scope).
fn unmodule(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut in_import = false;
    for line in source.lines() {
        let t = line.trim_start();
        if in_import {
            if t.contains(" from ") || t.ends_with(';') {
                in_import = false;
            }
            continue;
        }
        if t.starts_with("import ") && !t.starts_with("import(") {
            in_import = !(t.contains(" from ") || t.ends_with(';'));
            continue;
        }
        if let Some(rest) = t.strip_prefix("export ") {
            let indent = &line[..line.len() - t.len()];
            out.push_str(indent);
            out.push_str(rest);
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}


/// The runtime as one module for an app whose wasm is `<wasm_name>.wasm`
/// (and `.wasm.br`), without the sections in `stripped`.
pub fn runtime_js(source_root: &Path, stripped: &[&str], wasm_name: &str) -> Result<String, String> {
    let mut js = format!("// {wasm_name}.js: Makepad's web runtime and the app's start (packed by makepad-web-pack).\n");
    js.push_str(&runtime_body(source_root, stripped)?);
    js.push_str(&START_JS.replace("__WASM__", wasm_name));
    Ok(js)
}

/// The runtime without an app's start: the wasm bridge, the browser host,
/// its WebGL backend, the audio worklet and the threads' worker (as blob
/// sources). A packer appends its own start (`relax export-web`'s fetches
/// one deflated wasm).
pub fn runtime_body(source_root: &Path, stripped: &[&str]) -> Result<String, String> {
    let read = |rel: &str| std::fs::read_to_string(source_root.join(rel)).map_err(|e| format!("{}: {e}", source_root.join(rel).display()));
    let mut js = String::new();
    for rel in RUNTIME_JS {
        let source = strip_sections(&read(rel)?, stripped, rel)?;
        js.push_str(&format!("\n// ---- {rel}\n"));
        js.push_str(&unmodule(&source));
    }
    if !stripped.contains(&"threads") {
        let worklet = strip_sections(&read(AUDIO_WORKLET_JS)?, stripped, AUDIO_WORKLET_JS)?;
        js.push_str("\n// ---- the audio worklet, loaded from a blob (one file)\n");
        js.push_str(&format!("const MAKEPAD_AUDIO_WORKLET_SOURCE = {};\n", js_string(&worklet)));
        let worker = strip_sections(&read(WEB_WORKER_JS)?, stripped, WEB_WORKER_JS)?;
        js.push_str("\n// ---- the threads' worker, loaded from a blob (threaded builds)\n");
        js.push_str(&format!("const {WEB_WORKER_SOURCE} = {};\n", js_string(&worker)));
    }
    Ok(js)
}

/// The runtime and the start of a page whose ONE `<wasm_name>.wasm` ships raw
/// (`wasm-export`; the host compresses it on the wire): fetched once. The rest
/// of the start is [`runtime_js`]'s.
pub fn one_wasm_js(source_root: &Path, stripped: &[&str], wasm_name: &str) -> Result<String, String> {
    let from = START_JS.find(FETCH_START).ok_or("web_pack: START_JS lost its fetch")?;
    let to = START_JS.find(APP_START).ok_or("web_pack: START_JS lost start_app")?;
    let start = format!("{}{}{}", &START_JS[..from], ONE_WASM_FETCH_JS, &START_JS[to..]);
    let start = strip_sections(&start, &["threads"], "single-thread startup")?;
    let start = start.replace("makepad_crash_reporter.set_wasm(wasm);", "if (wasm._has_thread_support) throw new Error(\"This page requires an unshared wasm memory\");\n    makepad_crash_reporter.set_wasm(wasm);");
    let mut stripped = stripped.to_vec();
    stripped.push("threads");
    let mut js = format!("// {wasm_name}.js: Makepad's web runtime and the page's start (one wasm).\n");
    // The page ships only the code its traced runs reached, and those ran without the semantic
    // accessibility mirror (the trace host starts the app with `a11y_enabled: false`): a page
    // that turned it on would call into code the export left out.
    js.push_str("globalThis.makepadA11yEnabled = false;\n");
    js.push_str(&runtime_body(source_root, &stripped)?);
    js.push_str(&start.replace("__WASM__", wasm_name));
    Ok(js)
}

const FETCH_START: &str = "// The wasm's bytes: __WASM__.wasm.br";
const APP_START: &str = "export async function start_app";

/// Single self-contained host runtime ES module for peer-shipped Makepad WASM apps.
/// Exports `start_peer_app(wasmBytes, canvas, hostBridge, opts = {})` — zero fetch(),
/// zero new Function(), zero /api/crash beacons.
///
/// The runtime without the sections in `stripped` ([`PEER_HOST_STRIPPED`] for an app
/// on one unshared memory, [`PEER_HOST_THREADED_STRIPPED`] for a threaded one) and
/// without [`PEER_HOST_ALWAYS_STRIPPED`]; a `fetch(` the remaining runtime would call
/// (the network backend's HTTP) is refused before it is tried.
pub fn peer_host_js(source_root: &Path, stripped: &[&str]) -> Result<String, String> {
    let mut stripped = stripped.to_vec();
    for name in PEER_HOST_ALWAYS_STRIPPED {
        if !stripped.contains(&name) {
            stripped.push(name);
        }
    }
    let mut js = String::from("// host.js: Makepad's web runtime for a peer-shipped app (packed by makepad-web-pack).\n");
    js.push_str(&runtime_body(source_root, &stripped)?);
    js.push_str(&strip_sections(PEER_START_JS, &stripped, "peer startup")?);
    Ok(refuse_bare_calls(&js, "fetch(", "makepad_peer_no_network("))
}

/// Where `call` (`name(`) is called as a bare function: not a method
/// (`.name(`) and not the tail of a longer name.
fn bare_call_offsets(js: &str, call: &str) -> Vec<usize> {
    js.match_indices(call)
        .map(|(at, _)| at)
        .filter(|&at| {
            let before = js[..at].chars().next_back();
            !matches!(before, Some(c) if c.is_alphanumeric() || c == '_' || c == '$' || c == '.')
        })
        .collect()
}

/// `js` with every bare call of `call` turned into one of `with`.
fn refuse_bare_calls(js: &str, call: &str, with: &str) -> String {
    let mut out = String::with_capacity(js.len());
    let mut from = 0;
    for at in bare_call_offsets(js, call) {
        out.push_str(&js[from..at]);
        out.push_str(with);
        from = at + call.len();
    }
    out.push_str(&js[from..]);
    out
}

/// A peer-shipped app's start ([`peer_host_js`]).
const PEER_START_JS: &str = r#"
// ---- the peer-shipped app's start
// A peer-shipped app has no network of its own (its frame's CSP says
// connect-src 'none'): a request the runtime would make fails here, untried.
function makepad_peer_no_network(resource) {
    return Promise.reject(new TypeError("makepad: a peer-shipped app has no network (" + String(resource) + ")"));
}

// Whether this host keeps its threads: their worker and the audio worklet
// start from blobs, never fetched (`worker-src blob:`).
let makepad_peer_threads = false;
// @section threads
makepad_peer_threads = true;
globalThis.makepad_audio_worklet_url = URL.createObjectURL(new Blob([MAKEPAD_AUDIO_WORKLET_SOURCE], { type: "text/javascript" }));
globalThis.makepad_web_worker_url = URL.createObjectURL(new Blob([MAKEPAD_WEB_WORKER_SOURCE], { type: "text/javascript" }));
// @end threads

// Starts a peer-shipped app. `wasmBytes`: the module (an ArrayBuffer or a typed
// array, as it came over the data channel), compiled in place. `canvas`: its
// drawable. `hostBridge`: the MessagePort to the page that hosts it, carrying
// { channel, bytes } messages (Event::WebHostBytes / Cx::send_web_host_bytes),
// or null. `opts.memory`: an imported memory, if the module takes one;
// `opts.dispatch`: the host's dispatch object; `opts.resources`: the app's fonts
// and icons in hand (a Map or object of dependency path -> Uint8Array), provided
// before it starts; `opts.offlineResourcesOnly` (on unless false): nothing is
// fetched, a resource left out fails at once; `opts.onPhase(name)`: startup steps
// ("compiling", "starting", "resources"); `opts.onFirstFrame()`: the first frame
// is up, so the page can fade its loader; `opts.safeAreaInsets` ({top, right,
// bottom, left} in CSS px): the safe area its host measured, which an
// opaque-origin frame cannot read (later changes: the returned app's
// `set_external_safe_area_insets(insets)`); `opts.fold` ({posture_folded,
// posture_api_available, viewport_segments} in CSS px): the fold its host measured,
// in place of the frame's own (later changes: `set_external_fold(fold)`);
// `opts.displayRotation` (degrees clockwise, a quarter turn at a time): the app's
// picture turned on its canvas, for a host holding its display sideways, the canvas
// keeping its size (later changes: `set_display_rotation(deg)`; a host's own point on
// the canvas as the app's: `physical_to_logical_point(x, y)`);
// `opts.onWebGpuFallback({reason, kept})`:
// the browser rejected its WGSL, so the host starts it again (on a fresh canvas)
// to draw with WebGL2 instead of the frame reloading. Resolves to the running app.
// The message bridge comes from a blob: module, never the Function constructor,
// so the frame's CSP needs only
// `script-src blob: 'wasm-unsafe-eval'` and `worker-src blob:` (the audio worklet,
// and a threaded app's workers). A threaded app (one shared memory) needs a host
// that keeps its threads and a cross-origin isolated frame, which alone can share
// its memory with workers: without one it throws an error whose `code` is
// "cross_origin_isolated_required", before anything is compiled.
export async function start_peer_app(wasmBytes, canvas, hostBridge, opts = {}) {
    opts = opts || {};
    const on_phase = typeof opts.onPhase === "function" ? opts.onPhase : null;
    if (WasmBridge.parse_wasm_memory_limits(wasmBytes)?.shared) {
        if (!makepad_peer_threads) throw new Error("a single-thread peer host cannot run a shared-memory wasm module");
        if (typeof SharedArrayBuffer === "undefined" || globalThis.crossOriginIsolated !== true) {
            throw Object.assign(new Error("This app needs a cross-origin isolated page (COOP/COEP headers) for multicore WebAssembly."),
                { code: "cross_origin_isolated_required" });
        }
    }
    on_phase?.("compiling");
    const wasm = await WasmBridge.instantiate_wasm_bytes(wasmBytes, { _post_signal: _ => { } }, opts);
    makepad_crash_reporter.set_wasm(wasm);
    // The panic hook first, as the host's constructor would: the app is made before it.
    wasm.exports.wasm_init_panic_hook();
    const wasm_app = wasm.exports.wasm_create_app();
    const bridge = await WasmBridge.load_js_message_bridge(wasm, wasm_app);
    on_phase?.("starting");
    return new WasmWebGL(wasm, opts.dispatch || {}, canvas, {
        wasm_app,
        msg_class: bridge.msg_class,
        msg_code: bridge.code,
        host_bridge: hostBridge || null,
        resources: opts.resources || null,
        offlineResourcesOnly: opts.offlineResourcesOnly !== false,
        onPhase: on_phase,
        onFirstFrame: opts.onFirstFrame,
        safeAreaInsets: opts.safeAreaInsets || null,
        fold: opts.fold || null,
        displayRotation: opts.displayRotation || 0,
        onWebGpuFallback: opts.onWebGpuFallback,
    });
}
"#;

/// Static export accesses in our generated glue. Computed accesses are rejected:
/// adding a new callback must extend the package contract, never evade it.
pub fn export_references(js: &str) -> Result<std::collections::BTreeSet<String>, String> {
    let mut names = std::collections::BTreeSet::new();
    let tokens: Vec<&str> = js.split(|c: char| c.is_whitespace()).filter(|s| !s.is_empty()).collect();
    let compact = tokens.concat();
    for rest in compact.split(".exports").skip(1) {
        if rest.starts_with('[') || rest.starts_with("?.") {
            return Err("computed wasm export access in packaged glue".into());
        }
        if let Some(rest) = rest.strip_prefix('.') {
            let n = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$')).unwrap_or(rest.len());
            if n == 0 { return Err("invalid wasm export access in packaged glue".into()); }
            names.insert(rest[..n].to_string());
        }
    }
    Ok(names)
}

/// The exports a page's glue reads as globals (`WebAssembly.Global`): a threaded
/// build's stack pointer and thread-local block, and the flag that makes its
/// waits spin where it may not block (`__makepad_cannot_block`).
const GLOBAL_EXPORTS: [&str; 5] = ["__stack_pointer", "__tls_size", "__tls_align", "__tls_base", "__makepad_cannot_block"];

/// What a page's glue relies on in a module: its memories (each imported or
/// defined, shared or not) and its exports by kind.
struct ModuleContract {
    /// `(imported, shared)` for each memory.
    memories: Vec<(bool, bool)>,
    exports: std::collections::BTreeMap<String, u8>,
}

fn module_contract(wasm: &[u8]) -> Result<ModuleContract, String> {
    fn leb(bytes: &[u8], at: &mut usize) -> Result<usize, String> {
        let mut value = 0usize;
        for shift in (0..35).step_by(7) {
            let b = *bytes.get(*at).ok_or("truncated wasm export contract")?;
            *at += 1;
            if shift == 28 && b > 15 { return Err("invalid wasm u32".into()); }
            value |= ((b & 127) as usize) << shift;
            if b < 128 { return Ok(value); }
        }
        Err("invalid wasm u32".into())
    }
    fn byte(bytes: &[u8], at: &mut usize) -> Result<u8, String> {
        let b = *bytes.get(*at).ok_or("truncated wasm export contract")?;
        *at += 1;
        Ok(b)
    }
    fn name<'a>(bytes: &'a [u8], at: &mut usize) -> Result<&'a str, String> {
        let len = leb(bytes, at)?;
        let end = at.checked_add(len).ok_or("invalid wasm name length")?;
        let name = std::str::from_utf8(bytes.get(*at..end).ok_or("truncated wasm name")?).map_err(|e| e.to_string())?;
        *at = end;
        Ok(name)
    }
    /// Limits: whether they are shared.
    fn limits(bytes: &[u8], at: &mut usize) -> Result<bool, String> {
        let flags = byte(bytes, at)?;
        leb(bytes, at)?;
        if flags & 1 != 0 { leb(bytes, at)?; }
        Ok(flags & 2 != 0)
    }
    if wasm.get(..8) != Some(b"\0asm\x01\0\0\0") { return Err("invalid wasm header".into()); }
    let mut module = ModuleContract { memories: Vec::new(), exports: Default::default() };
    let mut at = 8;
    while at < wasm.len() {
        let section = wasm[at]; at += 1;
        let size = leb(wasm, &mut at)?;
        let end = at.checked_add(size).filter(|end| *end <= wasm.len()).ok_or("truncated wasm section")?;
        let bytes = &wasm[at..end];
        let mut p = 0;
        match section {
            2 => for _ in 0..leb(bytes, &mut p)? {
                name(bytes, &mut p)?;
                name(bytes, &mut p)?;
                match byte(bytes, &mut p)? {
                    0 => { leb(bytes, &mut p)?; }
                    1 => { byte(bytes, &mut p)?; limits(bytes, &mut p)?; }
                    2 => { let shared = limits(bytes, &mut p)?; module.memories.push((true, shared)); }
                    3 => { byte(bytes, &mut p)?; byte(bytes, &mut p)?; }
                    4 => { byte(bytes, &mut p)?; leb(bytes, &mut p)?; }
                    kind => return Err(format!("unknown wasm import kind {kind}")),
                }
            },
            5 => for _ in 0..leb(bytes, &mut p)? {
                let shared = limits(bytes, &mut p)?;
                module.memories.push((false, shared));
            },
            7 => for _ in 0..leb(bytes, &mut p)? {
                let export = name(bytes, &mut p)?.to_string();
                let kind = byte(bytes, &mut p)?;
                leb(bytes, &mut p)?;
                module.exports.insert(export, kind);
            },
            _ => {}
        }
        at = end;
    }
    Ok(module)
}

/// Whether a module is a threaded build's: its memory shared (imported as
/// `env.memory`, or defined). Its peer host keeps its threads
/// ([`PEER_HOST_THREADED_STRIPPED`]).
pub fn wasm_uses_shared_memory(wasm: &[u8]) -> Result<bool, String> {
    Ok(module_contract(wasm)?.memories.iter().any(|&(_, shared)| shared))
}

/// Check every static glue access against the linked module before writing a
/// page. Thread-only accesses have already been removed for this profile: glue
/// without its threads runs one unshared memory; glue with them (the workers'
/// source) one shared memory the module imports, which the page creates and
/// hands each worker. The memory the glue reads is the module's export or its
/// import; the stack pointer, the thread-local block and the wait flag are
/// globals ([`GLOBAL_EXPORTS`]), the function table a table, the rest functions.
pub fn check_exports(js: &str, wasm: &[u8]) -> Result<(), String> {
    let module = module_contract(wasm)?;
    let threaded = js.contains(WEB_WORKER_SOURCE);
    let memory_imported = match module.memories[..] {
        [(imported, false)] if !threaded => imported,
        [(true, true)] if threaded => true,
        _ if threaded => return Err("threaded page requires one shared wasm memory, imported (env.memory)".into()),
        _ => return Err("single-thread page requires one unshared wasm memory".into()),
    };
    for name in export_references(js)? {
        let kind = match name.as_str() {
            "memory" => 2,
            "__indirect_function_table" => 1,
            name if GLOBAL_EXPORTS.contains(&name) => 3,
            _ => 0,
        };
        if module.exports.get(&name) != Some(&kind) && !(name == "memory" && memory_imported) {
            return Err(format!("packaged glue requires missing wasm export {name} (kind {kind})"));
        }
    }
    Ok(())
}

const ONE_WASM_FETCH_JS: &str = r#"// The wasm's bytes: __WASM__.wasm, raw (the host compresses it on the wire).
async function pack_fetch_wasm(sizes, on_progress) {
    const response = await fetch("__WASM__.wasm");
    if (!response.ok) throw new Error(`__WASM__.wasm: ${response.status}`);
    const bytes = await pack_read(response, got => on_progress(got / sizes.raw));
    if (!pack_is_wasm(bytes)) throw new Error("__WASM__.wasm: not a wasm module");
    return bytes;
}

"#;

/// A JavaScript string literal.
fn js_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            '<' => out.push_str("\\x3c"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}


/// The app's start: fetch the wasm (brotli when the host serves it as
/// such or the browser can decode it; plain otherwise), compile, hand it
/// to the WebGL host, and report progress to the page's loader.
const START_JS: &str = r#"
// ---- the app's start
// @section threads
const pack_audio_worklet_url = URL.createObjectURL(new Blob([MAKEPAD_AUDIO_WORKLET_SOURCE], { type: "text/javascript" }));
globalThis.makepad_audio_worklet_url = pack_audio_worklet_url;
globalThis.makepad_web_worker_url = URL.createObjectURL(new Blob([MAKEPAD_WEB_WORKER_SOURCE], { type: "text/javascript" }));
// @end threads

function pack_is_wasm(bytes) {
    return bytes.length >= 4 && bytes[0] === 0 && bytes[1] === 0x61 && bytes[2] === 0x73 && bytes[3] === 0x6d;
}

function pack_brotli_stream_supported() {
    try { new DecompressionStream("brotli"); return true; } catch (_) { return false; }
}

// Reads a response body to the end, reporting bytes as they arrive.
async function pack_read(response, on_bytes) {
    const reader = response.body.getReader();
    const chunks = [];
    let got = 0;
    for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        chunks.push(value);
        got += value.length;
        on_bytes(got);
    }
    const out = new Uint8Array(got);
    let at = 0;
    for (const c of chunks) { out.set(c, at); at += c.length; }
    return out;
}

// The wasm's bytes: __WASM__.wasm.br decoded by the browser (a host that sends
// it as Content-Encoding: br) or by DecompressionStream, else __WASM__.wasm.
async function pack_fetch_wasm(sizes, on_progress) {
    try {
        const response = await fetch("__WASM__.wasm.br");
        if (response.ok && response.body) {
            const encoded = (response.headers.get("content-encoding") || "").includes("br");
            if (encoded) {
                return await pack_read(response, got => on_progress(got / sizes.raw));
            }
            if (pack_brotli_stream_supported()) {
                const decoded = new Response(response.body.pipeThrough(new DecompressionStream("brotli")));
                const bytes = await pack_read(decoded, got => on_progress(got / sizes.raw));
                if (pack_is_wasm(bytes)) return bytes;
            } else {
                // Some hosts decode without saying so: look at the first bytes.
                const reader = response.body.getReader();
                const first = await reader.read();
                if (!first.done && pack_is_wasm(first.value)) {
                    const rest = await pack_read(new Response(new ReadableStream({
                        start(c) { c.enqueue(first.value); },
                        async pull(c) { const r = await reader.read(); if (r.done) c.close(); else c.enqueue(r.value); },
                    })), got => on_progress(got / sizes.raw));
                    return rest;
                }
                reader.cancel();
            }
        }
    } catch (_) {
    }
    const response = await fetch("__WASM__.wasm");
    if (!response.ok) throw new Error(`__WASM__.wasm: ${response.status}`);
    return await pack_read(response, got => on_progress(got / sizes.raw));
}

export async function start_app(canvas, sizes, on_progress) {
    const bytes = await pack_fetch_wasm(sizes, on_progress);
    const limits = WasmBridge.parse_wasm_memory_limits(bytes);
    const module = await WebAssembly.compile(bytes);
    const wasm = await WasmBridge.instantiate_wasm(module, undefined, { _post_signal: _ => { } }, limits);
    if (!(wasm instanceof WebAssembly.Instance) && !(wasm && wasm.exports)) throw wasm;
    makepad_crash_reporter.set_wasm(wasm);
    return new WasmWebGL(wasm, {}, canvas);
}
"#;


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_strip_whole_and_refuse_unbalanced() {
        let src = "a\n// @section midi\nmidi()\n// @end midi\nb\n// @section xr\nxr()\n// @end xr\n";
        assert_eq!(strip_sections(src, &["midi"], "t.js").unwrap(), "a\nb\n// @section xr\nxr()\n// @end xr\n");
        assert!(strip_sections("// @section midi\nx\n", &["midi"], "t.js").is_err());
        assert!(strip_sections("// @section midi\nx\n", &[], "t.js").is_err(), "unbalanced, also when kept");
        // Sections nest: the outer one goes whole, the inner one alone.
        let nested = "a\n// @section threads\nt\n// @section bindgen\nb\n// @end bindgen\nu\n// @end threads\nc\n";
        assert_eq!(strip_sections(nested, &["threads"], "t.js").unwrap(), "a\nc\n");
        assert_eq!(strip_sections(nested, &["threads", "bindgen"], "t.js").unwrap(), "a\nc\n");
        assert_eq!(strip_sections(nested, &["bindgen"], "t.js").unwrap(), "a\n// @section threads\nt\nu\n// @end threads\nc\n");
        assert_eq!(strip_sections(nested, &[], "t.js").unwrap(), nested);
        let crossed = "// @section a\n// @section b\n// @end a\n// @end b\n";
        assert!(strip_sections(crossed, &[], "t.js").is_err() && strip_sections(crossed, &["b"], "t.js").is_err(), "crossed sections");
    }

    #[test]
    fn the_one_wasm_start_fetches_one_file() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let js = one_wasm_js(&root, &SECTIONS, "app").unwrap();
        assert!(js.contains("export async function start_app") && js.contains("fetch(\"app.wasm\")") && !js.contains("DecompressionStream(\"deflate\")"));
        assert!(!js.contains("app.wasm.br"));
    }

    /// A module exporting `names` (`check_exports` reads only its imports,
    /// memories and exports): the function table as a table, those in
    /// `globals` as globals, the rest as functions `() -> ()`. Single-threaded
    /// (`shared` false) it defines and exports one unshared memory; threaded it
    /// imports one shared memory as `env.memory`.
    fn module(names: &std::collections::BTreeSet<String>, shared: bool, globals: &[&str]) -> Vec<u8> {
        fn leb(mut v: usize, out: &mut Vec<u8>) {
            loop {
                let b = (v & 127) as u8;
                v >>= 7;
                if v == 0 { out.push(b); return; }
                out.push(b | 128);
            }
        }
        fn section(id: u8, body: Vec<u8>, out: &mut Vec<u8>) {
            out.push(id);
            leb(body.len(), out);
            out.extend(body);
        }
        let is_global = |n: &String| globals.contains(&n.as_str());
        let funcs: Vec<&String> = names.iter().filter(|n| *n != "memory" && *n != "__indirect_function_table" && !is_global(n)).collect();
        let vars: Vec<&String> = names.iter().filter(|n| is_global(n)).collect();
        let mut wasm = b"\0asm\x01\0\0\0".to_vec();
        section(1, vec![1, 0x60, 0, 0], &mut wasm);
        if shared {
            // one import, env.memory: limits with a maximum (1), shared (2), of one page
            let mut import = vec![1u8, 3];
            import.extend(b"env");
            import.push(6);
            import.extend(b"memory");
            import.extend([2, 3, 1, 1]);
            section(2, import, &mut wasm);
        }
        let mut func_section = Vec::new();
        leb(funcs.len(), &mut func_section);
        func_section.extend(std::iter::repeat(0).take(funcs.len()));
        section(3, func_section, &mut wasm);
        section(4, vec![1, 0x70, 0, 0], &mut wasm);
        if !shared {
            section(5, vec![1, 0, 1], &mut wasm);
        }
        let mut global_section = Vec::new();
        leb(vars.len(), &mut global_section);
        for _ in &vars {
            // mutable i32, i32.const 0
            global_section.extend([0x7f, 1, 0x41, 0, 0x0b]);
        }
        section(6, global_section, &mut wasm);
        let mut exports = Vec::new();
        leb(funcs.len() + vars.len() + if shared { 1 } else { 2 }, &mut exports);
        let mut export = |name: &str, kind: u8, index: usize| {
            leb(name.len(), &mut exports);
            exports.extend(name.as_bytes());
            exports.push(kind);
            leb(index, &mut exports);
        };
        if !shared {
            export("memory", 2, 0);
        }
        export("__indirect_function_table", 1, 0);
        for (i, name) in funcs.iter().enumerate() {
            export(name, 0, i);
        }
        for (i, name) in vars.iter().enumerate() {
            export(name, 3, i);
        }
        section(7, exports, &mut wasm);
        let mut code = Vec::new();
        leb(funcs.len(), &mut code);
        for _ in &funcs {
            code.extend([2, 0, 0x0b]);
        }
        section(10, code, &mut wasm);
        wasm
    }

    /// What no peer host may hold, threaded or not: string evaluation, crash
    /// beacons, any request (XHR, sockets, worker imports) and bare calls of
    /// `fetch`, `eval` or `Function`.
    fn assert_offline_host(case: &str, js: &str) {
        for banned in [
            "new Function(", "/api/crash", "/$report_error", "sendBeacon", "XMLHttpRequest", "WebSocket(", "importScripts",
        ] {
            assert!(!js.contains(banned), "the {case} peer host contains `{banned}`");
        }
        for call in ["fetch(", "eval(", "Function("] {
            assert_eq!(bare_call_offsets(js, call), Vec::<usize>::new(), "the {case} peer host calls `{call}`");
        }
    }

    #[test]
    fn peer_host_js_has_no_eval_no_crash_beacon_no_fetch() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let js = peer_host_js(&root, PEER_HOST_STRIPPED).unwrap();
        assert_offline_host("single-thread", &js);
        for banned in ["audio_worklet.js", "web_worker.js", WEB_WORKER_SOURCE, "@section threads", "makepad_peer_threads = true"] {
            assert!(!js.contains(banned), "the single-thread peer host contains `{banned}`");
        }
        // One module, one export: the start, which compiles bytes in hand and imports the bridge.
        let exports: Vec<&str> = js.lines().filter(|l| l.starts_with("export ")).collect();
        assert_eq!(exports, ["export async function start_peer_app(wasmBytes, canvas, hostBridge, opts = {}) {"]);
        assert!(js.contains("WasmBridge.instantiate_wasm_bytes(") && js.contains("WasmBridge.load_js_message_bridge("));
        assert!(js.contains("FromWasmHostBytes(") && js.contains("FromWasmPrepareVideoBytes("));
        // A peer-shipped app's resources go in before init, and offline is its default.
        assert!(js.contains("ToWasmProvideDependency(") && js.contains("ToWasmPeerResourceMode("));
        assert!(js.contains("offlineResourcesOnly: opts.offlineResourcesOnly !== false"));
        // The host's measure of the safe area, and its say on a WebGPU fallback, reach the app.
        assert!(js.contains("safeAreaInsets: opts.safeAreaInsets || null") && js.contains("onWebGpuFallback: opts.onWebGpuFallback"));
        assert!(js.contains("set_external_safe_area_insets(insets) {"));
        // So does its measure of the fold: a posture the frame's browser cannot report, or a split.
        assert!(js.contains("fold: opts.fold || null") && js.contains("set_external_fold(fold) {"));
        // And how it turned the display: the app draws the picture turned on a canvas of the same size.
        assert!(js.contains("displayRotation: opts.displayRotation || 0") && js.contains("set_display_rotation(deg) {"));
        assert!(js.contains("physical_to_logical_point(x, y) {") && js.contains("function makepad_physical_to_logical_point("));
        // The network backend's request is refused, not dropped: the call is still there.
        assert!(js.contains("makepad_peer_no_network(entry.fetch_url"));
        // Its glue accesses only static exports a single-threaded module has.
        let names = export_references(&js).unwrap();
        assert!(names.contains("wasm_get_js_message_bridge") && names.contains("wasm_create_app"));
        let single = module(&names, false, &[]);
        check_exports(&js, &single).unwrap();
        assert!(!wasm_uses_shared_memory(&single).unwrap());
        let mut shared = single.clone();
        let memory = shared.windows(4).position(|w| w == [5, 3, 1, 0]).unwrap();
        shared[memory + 3] = 2;
        assert!(wasm_uses_shared_memory(&shared).unwrap());
        assert!(check_exports(&js, &shared).is_err(), "a shared memory is refused");
        assert!(check_exports(&js, &module(&names, true, &GLOBAL_EXPORTS)).is_err(), "so is a threaded module");
        // The full runtime keeps its synchronous bridge.
        let all = runtime_body(&root, &[]).unwrap();
        assert!(all.contains("new Function(\"ToWasmMsg\", \"FromWasmMsg\", code)"));
    }

    /// A threaded peer host keeps its threads, offline: the worker and the
    /// worklet go in as sources, stripped of their sockets, their HTTP and
    /// wasm-bindgen, and start from blobs. Its glue pairs with a threaded
    /// module alone: one imported shared memory, the stack pointer, the
    /// thread-local block and the wait flag as globals.
    #[test]
    fn threaded_peer_host_runs_workers_from_blobs_and_needs_a_shared_memory() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let js = peer_host_js(&root, PEER_HOST_THREADED_STRIPPED).unwrap();
        assert_offline_host("threaded", &js);
        assert!(js.contains(&format!("const {WEB_WORKER_SOURCE} = ")) && js.contains("const MAKEPAD_AUDIO_WORKLET_SOURCE = "));
        assert!(js.contains("makepad_peer_threads = true;") && js.contains("globalThis.makepad_web_worker_url = URL.createObjectURL("));
        assert!(js.contains("code: \"cross_origin_isolated_required\""), "a frame that cannot share memory is told so");
        assert!(!js.contains("a peer-shipped app runs on an unshared wasm memory"));
        for name in ["bindgen", "worker-http", "websocket"] {
            let worker = strip_sections(&std::fs::read_to_string(root.join(WEB_WORKER_JS)).unwrap(), &[name], WEB_WORKER_JS).unwrap();
            assert!(worker.len() < std::fs::read_to_string(root.join(WEB_WORKER_JS)).unwrap().len(), "the worker has a `{name}` section");
        }
        let names = export_references(&js).unwrap();
        for name in ["wasm_thread_entrypoint", "__wasm_init_tls", "__stack_pointer", "__tls_size", "__makepad_cannot_block", "wasm_thread_alloc_tls_and_stack"] {
            assert!(names.contains(name), "the threaded glue reads {name}");
        }
        for name in &names {
            assert!(!name.starts_with("__wbindgen") && !name.starts_with("wasm_web_socket_") && !name.starts_with("wasm_network_ws_"), "stripped glue reads {name}");
        }
        let threaded = module(&names, true, &GLOBAL_EXPORTS);
        assert!(wasm_uses_shared_memory(&threaded).unwrap());
        check_exports(&js, &threaded).unwrap();
        assert!(check_exports(&js, &module(&names, false, &GLOBAL_EXPORTS)).is_err(), "an unshared memory is refused");
        let error = check_exports(&js, &module(&names, true, &[])).unwrap_err();
        assert!(error.ends_with("(kind 3)"), "a global the glue reads must be a global: {error}");
        // The full runtime keeps wasm-bindgen's threads; no peer host does.
        assert!(runtime_body(&root, &[]).unwrap().contains("__wbindgen_start"));
    }

    #[test]
    fn bare_calls_are_refused_and_methods_kept() {
        let js = "fetch(a); x.fetch(b); prefetch(c); await fetch(d)";
        assert_eq!(refuse_bare_calls(js, "fetch(", "no("), "no(a); x.fetch(b); prefetch(c); await no(d)");
    }

    #[test]
    fn modules_become_one_scope() {
        let src = "import { A,\n  B } from \"./a.js\";\nexport class C {}\nexport function f() {}\nconst x = import(\"y\");\n";
        assert_eq!(unmodule(src), "class C {}\nfunction f() {}\nconst x = import(\"y\");\n");
    }

    /// Every packed page picks its GPU API by what its module draws (`wasm_gpu_backends`, asked
    /// with its app: a build without the shader compiler draws its shader pack with WebGPU only
    /// when every entry has WGSL), what the page asks (`window.makepadWebBackend`) and whether
    /// the browser rejected its WGSL earlier in the tab session, however it is stripped; a
    /// module without the export is refused at pack time.
    #[test]
    fn every_packed_runtime_picks_its_gpu_by_what_the_module_draws() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for (case, js) in [
            ("full", runtime_js(&root, &[], "app")),
            ("everything stripped", runtime_js(&root, &SECTIONS, "app")),
            ("playback", runtime_js(&root, &PLAYBACK_JS_STRIPPED, "app")),
            ("one wasm", one_wasm_js(&root, &PLAYBACK_JS_STRIPPED, "app")),
            ("peer", peer_host_js(&root, PEER_HOST_STRIPPED)),
            ("threaded peer", peer_host_js(&root, PEER_HOST_THREADED_STRIPPED)),
        ] {
            let js = js.unwrap();
            assert!(js.contains("drawable: this.gpu_backends_drawn(),"), "{case}");
            assert!(js.contains("this.exports.wasm_gpu_backends(this.wasm_app)"), "{case}");
            assert!(js.contains("page_backend: window.makepadWebBackend,"), "{case}");
            assert!(js.contains("fell_back: makepad_webgpu_fell_back(makepad_session_storage()),"), "{case}");
            assert!(export_references(&js).unwrap().contains("wasm_gpu_backends"), "{case}");
        }
        let js = peer_host_js(&root, PEER_HOST_STRIPPED).unwrap();
        let mut names = export_references(&js).unwrap();
        check_exports(&js, &module(&names, false, &[])).unwrap();
        names.remove("wasm_gpu_backends");
        let error = check_exports(&js, &module(&names, false, &[])).unwrap_err();
        assert_eq!(error, "packaged glue requires missing wasm export wasm_gpu_backends (kind 0)");
    }

    #[test]
    fn the_real_runtime_strips_cleanly() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let all = runtime_js(&root, &[], "app").unwrap();
        let stripped = runtime_js(&root, &SECTIONS, "app").unwrap();
        assert!(stripped.len() < all.len());
        assert!(stripped.contains("export async function start_app") && stripped.contains("\"app.wasm.br\""));
    }

    #[test]
    fn playback_and_peer_stripped_runtimes_parse_cleanly() {
        use std::{io::Write, process::{Command, Stdio}};

        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for (case, source) in [
            ("playback", runtime_js(&root, &PLAYBACK_JS_STRIPPED, "app")),
            ("peer", peer_host_js(&root, PEER_HOST_STRIPPED)),
            ("threaded peer", peer_host_js(&root, PEER_HOST_THREADED_STRIPPED)),
            ("text-input", runtime_js(&root, &["text-input"], "app")),
            ("clipboard", runtime_js(&root, &["clipboard"], "app")),
        ] {
            let source = source.unwrap();
            let mut node = Command::new("node").args(["--input-type=module", "--check"])
                .stdin(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
            node.stdin.take().unwrap().write_all(source.as_bytes()).unwrap();
            let output = node.wait_with_output().unwrap();
            assert!(output.status.success(), "{case}: {}", String::from_utf8_lossy(&output.stderr));
        }
        // The threaded peer host's worker, as its blob holds it: a classic script.
        let mut stripped = PEER_HOST_THREADED_STRIPPED.to_vec();
        stripped.extend(PEER_HOST_ALWAYS_STRIPPED);
        let worker = strip_sections(&std::fs::read_to_string(root.join(WEB_WORKER_JS)).unwrap(), &stripped, WEB_WORKER_JS).unwrap();
        let mut node = Command::new("node").args(["--input-type=commonjs", "--check"])
            .stdin(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        node.stdin.take().unwrap().write_all(worker.as_bytes()).unwrap();
        let output = node.wait_with_output().unwrap();
        assert!(output.status.success(), "peer worker: {}", String::from_utf8_lossy(&output.stderr));
    }

    /// A top-level function or constant a section defines is used only
    /// inside that section: stripping the section must not leave a call to
    /// it (a helper added inside a section by mistake).
    #[test]
    fn section_definitions_stay_inside_their_section() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../platform/src/os/web");
        for file in ["web.js", "web_gl.js"] {
            let src = std::fs::read_to_string(root.join(file)).unwrap();
            for section in SECTIONS {
                let begin = format!("// @section {section}");
                let end = format!("// @end {section}");
                let mut inside = String::new();
                let mut rest = src.as_str();
                while let Some(b) = rest.find(&begin) {
                    let after = &rest[b..];
                    let e = after.find(&end).expect("balanced");
                    inside.push_str(&after[..e]);
                    rest = &after[e..];
                }
                let outside = strip_sections(&src, &[section], file).unwrap();
                // Top-level definitions only (column 0): locals of a method
                // are the method's own.
                for line in inside.lines() {
                    let name = line
                        .strip_prefix("function ")
                        .or_else(|| line.strip_prefix("const "))
                        .and_then(|r| r.split(|c: char| !(c.is_alphanumeric() || c == '_')).next())
                        .filter(|n| n.len() > 3);
                    if let Some(name) = name {
                        assert!(!outside.contains(name), "{file}: `{name}` is defined in section {section} but used outside it");
                    }
                }
            }
        }
    }
}
