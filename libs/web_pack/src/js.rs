//! The platform's web runtime as ONE JavaScript module for a packed app,
//! taken from the source tree at build time (never a copy kept here): the
//! wasm bridge, the accessibility tree (`a11y.js`), the browser host (`web.js`) and its WebGL backend
//! (`web_gl.js`) concatenated with their imports and exports resolved,
//! minus the marked sections the app does not use (`// @section <name>`
//! ... `// @end <name>` in those files; [`SECTIONS`]), plus the audio
//! worklet as an inline module and the app's start (`start_app`: fetch the
//! wasm, brotli when the host or the browser can decode it, plain
//! otherwise). Not minified: brotli takes the slack, and it stays readable.
//! [`peer_host_js`] is the same runtime for a peer-shipped app: its start
//! (`start_peer_app`) takes the wasm's bytes in hand and nothing in it
//! evaluates strings or reaches the network.

use std::path::Path;

/// The platform's JavaScript, in concatenation order (path from the
/// source root).
pub const RUNTIME_JS: [&str; 4] = ["libs/wasm_bridge/src/wasm_bridge.js", "platform/src/os/web/a11y.js", "platform/src/os/web/web.js", "platform/src/os/web/web_gl.js"];
pub const AUDIO_WORKLET_JS: &str = "platform/src/os/web/audio_worklet.js";
/// The worker a threaded build's threads run in (a module without imports).
pub const WEB_WORKER_JS: &str = "platform/src/os/web/web_worker.js";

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

/// The sections a peer-shipped app's host strips ([`peer_host_js`]): it runs
/// single-threaded in an opaque-origin sandboxed frame with `connect-src
/// 'none'`, so threads, MIDI, XR, websockets, live reload, crash uploads,
/// browser history, geolocation, the legacy XHR path and permission prompts
/// go. Text input, the clipboard, file dialogs, storage and video playback
/// stay.
pub const PEER_HOST_STRIPPED: &[&str] = &[
    "threads", "midi", "xr", "websocket", "live-reload",
    "crash-upload", "history", "geolocation", "legacy-http", "permissions",
];

/// What a peer host strips whatever it is asked: the threads (one unshared
/// memory) and the message bridge's Function-constructor path (`legacy-eval`
/// in `wasm_bridge.js`; `start_peer_app` imports the bridge from a blob).
const PEER_HOST_ALWAYS_STRIPPED: [&str; 2] = ["threads", "legacy-eval"];

/// Removes the sections named in `strip` (`// @section <name>` through
/// `// @end <name>`, both lines included). Unbalanced markers are an error:
/// a half-stripped runtime would fail in the browser instead of here.
pub fn strip_sections(source: &str, strip: &[&str], file: &str) -> Result<String, String> {
    let mut out = String::with_capacity(source.len());
    let mut skipping: Option<String> = None;
    for (i, line) in source.lines().enumerate() {
        let t = line.trim();
        if let Some(name) = t.strip_prefix("// @section ") {
            let name = name.trim();
            if skipping.is_some() {
                return Err(format!("{file}:{}: section `{name}` starts inside another", i + 1));
            }
            if strip.contains(&name) {
                skipping = Some(name.to_string());
                continue;
            }
        } else if let Some(name) = t.strip_prefix("// @end ") {
            if skipping.as_deref() == Some(name.trim()) {
                skipping = None;
                continue;
            }
        }
        if skipping.is_none() {
            out.push_str(line);
            out.push('\n');
        }
    }
    if let Some(name) = skipping {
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
        let worklet = read(AUDIO_WORKLET_JS)?;
        js.push_str("\n// ---- the audio worklet, loaded from a blob (one file)\n");
        js.push_str(&format!("const MAKEPAD_AUDIO_WORKLET_SOURCE = {};\n", js_string(&worklet)));
        let worker = read(WEB_WORKER_JS)?;
        js.push_str("\n// ---- the threads' worker, loaded from a blob (threaded builds)\n");
        js.push_str(&format!("const MAKEPAD_WEB_WORKER_SOURCE = {};\n", js_string(&worker)));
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
/// The runtime without the sections in `stripped` (normally [`PEER_HOST_STRIPPED`])
/// and without [`PEER_HOST_ALWAYS_STRIPPED`]; a `fetch(` the remaining runtime
/// would call (the network backend's HTTP) is refused before it is tried.
pub fn peer_host_js(source_root: &Path, stripped: &[&str]) -> Result<String, String> {
    let mut stripped = stripped.to_vec();
    for name in PEER_HOST_ALWAYS_STRIPPED {
        if !stripped.contains(&name) {
            stripped.push(name);
        }
    }
    let mut js = String::from("// host.js: Makepad's web runtime for a peer-shipped app (packed by makepad-web-pack).\n");
    js.push_str(&runtime_body(source_root, &stripped)?);
    js.push_str(PEER_START_JS);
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
// is up, so the page can fade its loader. The message bridge comes from a
// blob: module, never the Function constructor, so the frame's CSP needs only
// `script-src blob: 'wasm-unsafe-eval'` and `worker-src blob:` (the audio worklet).
export async function start_peer_app(wasmBytes, canvas, hostBridge, opts = {}) {
    opts = opts || {};
    const on_phase = typeof opts.onPhase === "function" ? opts.onPhase : null;
    on_phase?.("compiling");
    const wasm = await WasmBridge.instantiate_wasm_bytes(wasmBytes, { _post_signal: _ => { } }, opts);
    if (wasm._has_thread_support) throw new Error("a peer-shipped app runs on an unshared wasm memory");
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

/// Check every static glue access against the linked module before writing a
/// page. Thread-only accesses have already been removed for this profile.
pub fn check_exports(js: &str, wasm: &[u8]) -> Result<(), String> {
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
    if wasm.get(..8) != Some(b"\0asm\x01\0\0\0") { return Err("invalid wasm header".into()); }
    let mut exports = std::collections::BTreeMap::new();
    let mut at = 8;
    while at < wasm.len() {
        let section = wasm[at]; at += 1;
        let size = leb(wasm, &mut at)?;
        let end = at.checked_add(size).filter(|end| *end <= wasm.len()).ok_or("truncated wasm section")?;
        if section == 5 {
            let mut p = at;
            if leb(wasm, &mut p)? != 1 || leb(wasm, &mut p)? & 2 != 0 {
                return Err("single-thread page requires one unshared wasm memory".into());
            }
        }
        if section == 7 {
            let bytes = &wasm[at..end];
            let mut p = 0;
            for _ in 0..leb(bytes, &mut p)? {
                let len = leb(bytes, &mut p)?;
                let name_end = p.checked_add(len).ok_or("invalid export name length")?;
                let name = std::str::from_utf8(bytes.get(p..name_end).ok_or("truncated export name")?).map_err(|e| e.to_string())?;
                p = name_end;
                let kind = *bytes.get(p).ok_or("missing export kind")?; p += 1;
                leb(bytes, &mut p)?;
                exports.insert(name.to_string(), kind);
            }
        }
        at = end;
    }
    for name in export_references(js)? {
        let kind = if name == "memory" { 2 } else if name == "__indirect_function_table" { 1 } else { 0 };
        if exports.get(&name) != Some(&kind) {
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
    }

    #[test]
    fn the_one_wasm_start_fetches_one_file() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let js = one_wasm_js(&root, &SECTIONS, "app").unwrap();
        assert!(js.contains("export async function start_app") && js.contains("fetch(\"app.wasm\")") && !js.contains("DecompressionStream(\"deflate\")"));
        assert!(!js.contains("app.wasm.br"));
    }

    /// A single-threaded module (one unshared memory) exporting `names`: the
    /// memory and the function table with their own kinds, the rest as
    /// functions `() -> ()` (`check_exports` reads only the export section).
    fn single_thread_module(names: &std::collections::BTreeSet<String>) -> Vec<u8> {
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
        let funcs: Vec<&String> = names.iter().filter(|n| *n != "memory" && *n != "__indirect_function_table").collect();
        let mut wasm = b"\0asm\x01\0\0\0".to_vec();
        section(1, vec![1, 0x60, 0, 0], &mut wasm);
        let mut func_section = Vec::new();
        leb(funcs.len(), &mut func_section);
        func_section.extend(std::iter::repeat(0).take(funcs.len()));
        section(3, func_section, &mut wasm);
        section(4, vec![1, 0x70, 0, 0], &mut wasm);
        section(5, vec![1, 0, 1], &mut wasm);
        let mut exports = Vec::new();
        leb(funcs.len() + 2, &mut exports);
        let mut export = |name: &str, kind: u8, index: usize| {
            leb(name.len(), &mut exports);
            exports.extend(name.as_bytes());
            exports.push(kind);
            leb(index, &mut exports);
        };
        export("memory", 2, 0);
        export("__indirect_function_table", 1, 0);
        for (i, name) in funcs.iter().enumerate() {
            export(name, 0, i);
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

    #[test]
    fn peer_host_js_has_no_eval_no_crash_beacon_no_fetch() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let js = peer_host_js(&root, PEER_HOST_STRIPPED).unwrap();
        for banned in [
            "new Function(", "/api/crash", "/$report_error", "audio_worklet.js", "web_worker.js",
            "sendBeacon", "XMLHttpRequest", "WebSocket(", "importScripts", "MAKEPAD_WEB_WORKER_SOURCE",
        ] {
            assert!(!js.contains(banned), "the peer host contains `{banned}`");
        }
        for call in ["fetch(", "eval(", "Function("] {
            assert_eq!(bare_call_offsets(&js, call), Vec::<usize>::new(), "the peer host calls `{call}`");
        }
        // One module, one export: the start, which compiles bytes in hand and imports the bridge.
        let exports: Vec<&str> = js.lines().filter(|l| l.starts_with("export ")).collect();
        assert_eq!(exports, ["export async function start_peer_app(wasmBytes, canvas, hostBridge, opts = {}) {"]);
        assert!(js.contains("WasmBridge.instantiate_wasm_bytes(") && js.contains("WasmBridge.load_js_message_bridge("));
        assert!(js.contains("FromWasmHostBytes(") && js.contains("FromWasmPrepareVideoBytes("));
        // A peer-shipped app's resources go in before init, and offline is its default.
        assert!(js.contains("ToWasmProvideDependency(") && js.contains("ToWasmPeerResourceMode("));
        assert!(js.contains("offlineResourcesOnly: opts.offlineResourcesOnly !== false"));
        // The network backend's request is refused, not dropped: the call is still there.
        assert!(js.contains("makepad_peer_no_network(entry.fetch_url"));
        // Its glue accesses only static exports a single-threaded module has.
        let names = export_references(&js).unwrap();
        assert!(names.contains("wasm_get_js_message_bridge") && names.contains("wasm_create_app"));
        check_exports(&js, &single_thread_module(&names)).unwrap();
        let mut shared = single_thread_module(&names);
        let memory = shared.windows(4).position(|w| w == [5, 3, 1, 0]).unwrap();
        shared[memory + 3] = 2;
        assert!(check_exports(&js, &shared).is_err(), "a shared memory is refused");
        // The full runtime keeps its synchronous bridge.
        let all = runtime_body(&root, &[]).unwrap();
        assert!(all.contains("new Function(\"ToWasmMsg\", \"FromWasmMsg\", code)"));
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
