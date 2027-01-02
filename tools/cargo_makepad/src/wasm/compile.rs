use crate::makepad_network::http_server::*;
use crate::makepad_network::{NetworkConfig, NetworkRuntime};
use crate::makepad_shell::*;
use crate::makepad_wasm_strip::*;
use crate::font_assets::{no_skip, remove_existing_fonts, FontAssetManifest, FontPackage};
use crate::server_manager::WasmServerOwnershipGuard;
use crate::utils::*;
use super::relax::{self, Compiler};
use super::size_report::{print_compiler_comparison_table, print_package_size_report, CompilerSizes};
use makepad_filesystem_watcher::{FileSystemWatcher, WatchRoot};
use makepad_micro_serde::{SerJson, SerJsonState};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    fs::File,
    io::prelude::*,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Command,
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};

pub struct WasmBuildResult {
    app_dir: PathBuf,
}

#[derive(Clone, Copy)]
pub struct WasmConfig {
    pub compiler: Compiler,
    pub compare_compilers: bool,
    pub strip: bool,
    pub lan: bool,
    pub port: Option<u16>,
    pub brotli: bool,
    pub bindgen: bool,
    pub threads: bool,
    pub optimize_size: bool,
    pub wasm_opt: bool,
    pub production: bool,
    /// Whole-program optimisation at the link (`--lto=<off|thin|fat>`; `--production`: thin).
    pub lto: Option<&'static str>,
    /// The base optimisation level (`--opt-level=<z|s|2|3>`).
    pub opt_level: &'static str,
    /// Panics trap without a message, which goes to a symbol file (`--panic=trap`, a pass over the
    /// linked module that optimises it for size too; what `--production` does).
    pub panic_trap: Option<bool>,
    pub no_location_detail: bool,
    pub size_report: bool,
    pub keep_names: bool,
    pub split: bool,
    pub split_auto: bool,
    pub split_functions: bool,
    pub split_functions_threshold: usize,
    pub hot_reload: bool,
    /// Export the indirect function table, growable, so the page can link
    /// runtime-generated modules into it (platform `wasm_link`).
    pub link_table: bool,
    /// Crates built at another level, 3 unless named (`--opt-speed=a,b:s`): the
    /// size-optimised default (z) slows interpreter loops and math several times.
    pub opt_speed: Option<&'static str>,
    /// `--pack=<preset>` (and `--strict`): collect, then pack from what
    /// the run saw (see `super::pack`).
    pub pack: Option<(makepad_web_pack::pack::PackPreset, bool)>,
    /// `MAKEPAD_WEB_BACKEND`: the GPU API the page asks for (`auto`: WebGPU where it starts,
    /// else WebGL2).
    pub web_backend: makepad_web_pack::pack::WebBackend,
}

#[derive(SerJson, Clone)]
struct WasmHotReloadEvent {
    kind: String,
    file_name: String,
    content: String,
}

enum WasmHotReloadCommand {
    LiveChange { file_name: String, content: String },
    Rebuild,
}

struct WasmHotReloadPlan {
    roots: Vec<WatchRoot>,
    files_by_root: HashMap<String, Vec<String>>,
    initial_contents: HashMap<String, String>,
    initial_script_mod_bodies: HashMap<String, Vec<String>>,
}

struct WasmHotReloadWatcher {
    _watcher: FileSystemWatcher,
}

#[derive(Clone)]
struct WasmRebuildPlan {
    config: WasmConfig,
    args: Vec<String>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AutoSplitOutcome {
    NotAttempted,
    Deferred,
    StartupPathFallback,
}

fn format_section_counts(summary: &WasmSectionSummary) -> String {
    if summary.counts.is_empty() {
        return "none".to_string();
    }

    summary
        .counts
        .iter()
        .map(|(name, count)| {
            if *count == 1 {
                name.clone()
            } else {
                format!("{name} x{count}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn print_wasm_size_report(report: &WasmSizeReport) {
    println!("Wasm size report:");
    println!("  original:  {} bytes", report.original_bytes);
    println!("  stripped:  {} bytes", report.stripped_bytes);
    println!("  optimized: {} bytes", report.optimized_bytes);
    println!(
        "  debug sections removed:  {} bytes ({})",
        report.debug_sections.total_bytes,
        format_section_counts(&report.debug_sections)
    );
    println!(
        "  custom sections removed: {} bytes ({})",
        report.custom_sections.total_bytes,
        format_section_counts(&report.custom_sections)
    );
}

fn print_wasm_split_report(primary_bytes: usize, split_bytes: usize, segments: usize) {
    println!("Wasm split report:");
    println!("  primary wasm:    {} bytes", primary_bytes);
    println!("  split data blob: {} bytes", split_bytes);
    println!("  segment count:   {}", segments);
    println!("  split total:     {} bytes", primary_bytes + split_bytes);
}

const MIN_BINARYEN_VERSION: u32 = 116;

fn parse_binaryen_version(output: &str) -> Option<u32> {
    let version = output.split_once("version")?.1;
    version
        .split(|character: char| !character.is_ascii_digit())
        .find(|part| !part.is_empty())?
        .parse()
        .ok()
}

/// Run pinned-compatible Binaryen wasm-opt -Oz on the given wasm bytes.
/// Returns the optimized bytes on success, or the original bytes on failure (with a note).
fn try_wasm_opt(data: &[u8], cwd: &Path, extra_passes: &[&str]) -> Vec<u8> {
    let version_output = match Command::new("wasm-opt")
        .arg("--version")
        .current_dir(cwd)
        .output()
    {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            println!(
                "wasm-opt: skipped (version check failed{})",
                if stderr.trim().is_empty() {
                    "".to_string()
                } else {
                    format!(": {}", stderr.lines().next().unwrap_or(stderr.trim()))
                }
            );
            return data.to_vec();
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            println!(
                "wasm-opt: skipped (not found on PATH; optional Binaryen >= {MIN_BINARYEN_VERSION})"
            );
            return data.to_vec();
        }
        Err(error) => {
            println!("wasm-opt: skipped (version check failed: {error})");
            return data.to_vec();
        }
    };
    let version_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&version_output.stdout),
        String::from_utf8_lossy(&version_output.stderr)
    );
    let Some(version) = parse_binaryen_version(&version_text) else {
        println!("wasm-opt: skipped (unrecognized Binaryen version output)");
        return data.to_vec();
    };
    if version < MIN_BINARYEN_VERSION {
        println!(
            "wasm-opt: skipped (Binaryen {version} is older than pinned minimum {MIN_BINARYEN_VERSION})"
        );
        return data.to_vec();
    }

    let build_dir = cwd.join("target/makepad-wasm-opt-tmp");
    if fs::create_dir_all(&build_dir).is_err() {
        println!("wasm-opt: skipped (cannot create temp dir)");
        return data.to_vec();
    }
    let in_path = build_dir.join("in.wasm");
    let out_path = build_dir.join("out.wasm");
    if fs::write(&in_path, data).is_err() {
        println!("wasm-opt: skipped (cannot write temp file)");
        return data.to_vec();
    }
    let _ = fs::remove_file(&out_path);
    let mut args = vec![
        // Keep -Oz within the web target's instruction set. Enabling all
        // proposals lets Binaryen introduce e.g. GC and typed references.
        "--enable-bulk-memory".into(),
        "--enable-mutable-globals".into(),
        "--enable-sign-ext".into(),
        "--enable-nontrapping-float-to-int".into(),
        "--enable-reference-types".into(),
        "--enable-multivalue".into(),
        "--enable-simd".into(),
        "--enable-threads".into(),
        "-Oz".into(),
    ];
    args.extend(extra_passes.iter().map(|pass| pass.to_string()));
    args.extend(["-o".into(), out_path.to_string_lossy().into_owned(), in_path.to_string_lossy().into_owned()]);
    let status = Command::new("wasm-opt")
        .args(&args)
        .current_dir(cwd)
        .output();
    match status {
        Ok(ref output) if output.status.success() => match fs::read(&out_path) {
            Ok(optimized) => {
                let _ = fs::remove_file(&in_path);
                let _ = fs::remove_file(&out_path);
                if let Err(e) = makepad_wasm_strip::opt::ir::decode(&optimized)
                    .and_then(|module| makepad_wasm_strip::opt::ir::validate_module(&module))
                {
                    println!("wasm-opt: skipped (Binaryen {version} output incompatible with wasm-strip: {e})");
                    return data.to_vec();
                }
                println!(
                    "wasm-opt: Binaryen {version} -Oz{}, {} -> {} bytes",
                    if extra_passes.is_empty() { "" } else { " + folding" },
                    data.len(),
                    optimized.len()
                );
                return optimized;
            }
            Err(_) => {
                println!("wasm-opt: skipped (cannot read output)");
            }
        },
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.trim().is_empty() {
                println!("wasm-opt: skipped (Binaryen wasm-opt -Oz failed)");
            } else {
                println!(
                    "wasm-opt: skipped ({})",
                    stderr.lines().next().unwrap_or(stderr.trim())
                );
            }
        }
        Err(e) => {
            println!("wasm-opt: skipped ({e})");
        }
    }
    let _ = fs::remove_file(&in_path);
    let _ = fs::remove_file(&out_path);
    data.to_vec()
}

const FOLD_PASSES: &[&str] = &[
    "--merge-similar-functions", "--code-folding", "--duplicate-function-elimination",
];

/// A smaller code section can cost more on the wire. Retain the winning
/// Brotli stream so the packager can write it without compressing it again.
fn optimize_brotli(wasm: &mut Vec<u8>, cwd: &Path) -> Vec<u8> {
    let mut best = makepad_web_pack::brotli(wasm);
    let folded = try_wasm_opt(wasm, cwd, FOLD_PASSES);
    let have_fold = *wasm != folded;
    println!("wasm-opt: original {} bytes Brotli q11", best.len());
    let ordered = makepad_wasm_strip::opt::reorder_for_size(wasm);
    let mut consider = |name: &str, candidate: Vec<u8>| {
        if candidate == *wasm { return; }
        let compressed = makepad_web_pack::brotli(&candidate);
        println!("wasm-opt: {name} {} bytes, {} bytes Brotli q11", candidate.len(), compressed.len());
        if compressed.len() < best.len() {
            *wasm = candidate;
            best = compressed;
        }
    };
    match ordered {
        Ok(bytes) => consider("ordered", bytes),
        Err(e) => println!("wasm-opt: skipped reordering ({e})"),
    }
    if have_fold {
        match makepad_wasm_strip::opt::reorder_for_size(&folded) {
            Ok(bytes) if bytes != folded => consider("folded and ordered", bytes),
            Ok(_) => {}
            Err(e) => println!("wasm-opt: skipped reordering folded module ({e})"),
        }
        consider("folded", folded);
    }
    best
}

fn print_brotli_size_report(
    wasm_bytes: usize,
    wasm_brotli_bytes: usize,
    split_bytes: Option<usize>,
    split_brotli_bytes: Option<usize>,
    secondary: Option<(usize, usize)>,
) {
    println!("Brotli size report:");
    println!(
        "  wasm:            {} -> {} bytes",
        wasm_bytes, wasm_brotli_bytes
    );
    if let (Some(split_bytes), Some(split_brotli_bytes)) = (split_bytes, split_brotli_bytes) {
        println!(
            "  split data blob: {} -> {} bytes",
            split_bytes, split_brotli_bytes
        );
    }
    if let Some((raw, compressed)) = secondary {
        println!("  secondary wasm:  {raw} -> {compressed} bytes");
    }
    if split_brotli_bytes.is_some() || secondary.is_some() {
        let total = wasm_brotli_bytes + split_brotli_bytes.unwrap_or_default()
            + secondary.map_or(0, |(_, bytes)| bytes);
        println!("  compressed total: {total} bytes");
    }
}

/// FNV-1a over the bytes, 16 hex chars: enough to make a changed build a new URL.
fn content_hash_hex(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// A package artifact of a previous build of `build_bin`: the primary wasm, the secondary
/// (function-split) wasm, the split data blob or the hashed page bridge, including their
/// `.br` siblings. The analysis-only `<bin>.names.wasm` is not one.
fn is_package_artifact(build_bin: &str, file_name: &str) -> bool {
    let name = file_name.strip_suffix(".br").unwrap_or(file_name);
    let Some(rest) = name.strip_prefix(build_bin) else {
        return false;
    };
    let mid = if let Some(mid) = rest.strip_suffix(".wasm") {
        mid.strip_prefix(".secondary").unwrap_or(mid)
    } else if let Some(mid) = rest.strip_suffix(".bin") {
        match mid.strip_prefix(".data") {
            Some(mid) => mid,
            None => return false,
        }
    } else if let Some(mid) = rest.strip_suffix(".js") {
        match mid.strip_prefix(".host") {
            Some(mid) if !mid.is_empty() => mid,
            _ => return false,
        }
    } else {
        return false;
    };
    match mid.strip_prefix('.') {
        None => mid.is_empty(),
        Some(hash) => hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
    }
}

fn remove_package_artifacts(app_dir: &Path, build_bin: &str) {
    let Ok(entries) = fs::read_dir(app_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        if is_package_artifact(build_bin, file_name) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

pub fn generate_html(
    wasm: &str,
    split_data_path: Option<&str>,
    secondary_wasm_path: Option<&str>,
    defer_secondary_wasm: bool,
    host_bridge_path: Option<&str>,
    config: &WasmConfig,
) -> String {
    let init = if config.bindgen {
        format!(
            "
            const {{init_env}} = await import('./makepad_wasm_bridge/wasm_bridge.js');
            const init = (await import('./bindgen.js')).default;
    
            let env = {{}};
            let set_wasm = init_env(env);
            let module = await WebAssembly.compileStreaming(fetch('./{wasm}.wasm'))
            let wasm = await init({{module_or_path: module}}, env);
            set_wasm(wasm);

            wasm._has_thread_support = typeof SharedArrayBuffer !== 'undefined'
                && wasm.exports.memory.buffer instanceof SharedArrayBuffer;
            wasm._memory = wasm.exports.memory;
            wasm._module = module;
            const {{WasmWebGL}} = await import('./makepad_platform/web_gl.js');
            "
        )
    } else {
        let defer_secondary = if defer_secondary_wasm {
            ", defer_secondary_wasm: true"
        } else {
            ""
        };
        let split_options = match (split_data_path, secondary_wasm_path) {
            (Some(data), Some(funcs)) => format!(
                ", undefined, {{ split_data_url: '{data}', secondary_wasm_url: '{funcs}'{defer_secondary} }}"
            ),
            (Some(data), None) => format!(", undefined, {{ split_data_url: '{data}' }}"),
            (None, Some(funcs)) => format!(
                ", undefined, {{ secondary_wasm_url: '{funcs}'{defer_secondary} }}"
            ),
            (None, None) => String::new(),
        };
        format!(
            "
            const {{WasmWebGL}} = await import('./makepad_platform/web_gl.js');
            const wasm = await WasmWebGL.fetch_and_instantiate_wasm(
                './{wasm}.wasm'{split_options}
            );
            "
        )
    };
    let (host_preload, host_import, host_options) = match host_bridge_path {
        Some(path) => (
            format!("\n        <link rel='modulepreload' href='{path}'>"),
            format!("\n                const createHostBridge = (await import('{path}')).default;"),
            ", { host_bridge: createHostBridge() }",
        ),
        None => (String::new(), String::new(), ""),
    };
    let page_backend = match config.web_backend.page_script() {
        script if script.is_empty() => script,
        script => format!("\n            // MAKEPAD_WEB_BACKEND: the GPU API this page asks for (`?backend=` still wins).\n            {script}"),
    };
    let auto_reload_script = if config.hot_reload {
        "\n        <script type='module' src='./makepad_platform/auto_reload.js'></script>"
    } else {
        ""
    };
    let preloads = if config.bindgen {
        "
        <link rel='modulepreload' href='./makepad_wasm_bridge/wasm_bridge.js'>
        <link rel='modulepreload' href='./bindgen.js'>
        <link rel='modulepreload' href='./makepad_platform/web_gl.js'>
        <link rel='modulepreload' href='./makepad_platform/web_gpu.js'>
        "
    } else {
        "
        <link rel='modulepreload' href='./makepad_platform/web_gl.js'>
        <link rel='modulepreload' href='./makepad_platform/web_gpu.js'>
        "
    };

    format!(
        "
    <!DOCTYPE html>
    <html>
    <head>
        <meta charset='utf-8'>
        <meta name='viewport' content='width=device-width, initial-scale=1.0, maximum-scale=1.0, user-scalable=no'>
        <title>{wasm}</title>
        {preloads}{host_preload}
        <script type='module'>
            const reportBrowserIssue = async (kind, data) => {{
                try {{
                    const reporter = window.makepad_crash_reporter;
                    if (reporter && typeof reporter.report === 'function') {{
                        return reporter.report(kind, data);
                    }}
                    const payload = JSON.stringify({{
                        v: 1,
                        kind,
                        app: location.pathname.split('/').filter(Boolean)[0] || '',
                        href: location.href,
                        user_agent: navigator.userAgent,
                        time: Date.now(),
                        wasm_memory_bytes: null,
                        hardware_concurrency: Number.isFinite(navigator.hardwareConcurrency)
                            ? navigator.hardwareConcurrency
                            : null,
                        has_thread_support: typeof SharedArrayBuffer !== 'undefined'
                            && (typeof crossOriginIsolated === 'undefined' || crossOriginIsolated === true),
                        breadcrumbs: [],
                        data
                    }});
                    const encoded = encodeURIComponent(payload.slice(0, 8192));
                    await fetch('/$report_error?data=' + encoded, {{cache: 'no-store'}});
                }} catch (_error) {{
                }}
            }};
            window.makepad_report_browser_issue = reportBrowserIssue;
            // A development page checks GL errors and framebuffer completeness
            // (a shipped page never does: each query stalls on the GPU).
            window.makepad_gl_checks = true;{page_backend}
            
            window.addEventListener('error', (event) => {{
                let stack = '';
                if (event.error && event.error.stack) {{
                    stack = '' + event.error.stack;
                }}
                reportBrowserIssue('window.error', {{
                    message: event.message || '',
                    filename: event.filename || '',
                    lineno: event.lineno || 0,
                    colno: event.colno || 0,
                    stack
                }});
            }});

            window.addEventListener('unhandledrejection', (event) => {{
                let reason_message = '';
                let reason_stack = '';
                if (typeof event.reason === 'string') {{
                    reason_message = event.reason;
                }} else if (event.reason) {{
                    reason_message = event.reason.message ? '' + event.reason.message : '' + event.reason;
                    reason_stack = event.reason.stack ? '' + event.reason.stack : '';
                }}
                reportBrowserIssue('window.unhandledrejection', {{
                    reason_message,
                    reason_stack
                }});
            }});

            try {{
                const {{makepad_crash_reporter}} = await import('./makepad_platform/web.js');
                {init}
                makepad_crash_reporter.set_wasm(wasm);{host_import}
                class MyWasmApp {{
                    constructor(wasm) {{
                        let canvas = document.getElementsByClassName('full_canvas')[0];
                        this.webgl = new WasmWebGL (wasm, this, canvas{host_options});
                    }}
                }}
                let app = new MyWasmApp(wasm);
            }} catch (error) {{
                reportBrowserIssue('startup.exception', {{
                    message: error && error.message ? '' + error.message : '' + error,
                    stack: error && error.stack ? '' + error.stack : ''
                }});
                throw error;
            }}
        </script>
        {auto_reload_script}
        <link rel='stylesheet' type='text/css' href='./makepad_platform/full_canvas.css'>
    </head> 
    <body>
        <canvas class='full_canvas'></canvas>
            <div class='canvas_loader' >
            <div style=''>
            Loading..
            </div>
        </div>
    </body>
    </html>
    "
    )
}

fn brotli_compress(dest_path: &PathBuf) -> usize {
    let data = fs::read(dest_path).expect("Can't read file");
    write_brotli(dest_path, &makepad_web_pack::brotli(&data))
}

fn write_brotli(dest_path: &Path, brotli_data: &[u8]) -> usize {
    let source_file_name = dest_path.file_name().unwrap().to_string_lossy().to_string();
    let dest_path_br = dest_path
        .parent()
        .unwrap()
        .join(&format!("{}.br", source_file_name));
    let mut brotli_file = File::create(dest_path_br).unwrap();
    brotli_file.write_all(brotli_data).unwrap();
    brotli_data.len()
}

fn remove_brotli_artifact(dest_path: &PathBuf) {
    let source_file_name = match dest_path.file_name() {
        Some(name) => name.to_string_lossy().to_string(),
        None => return,
    };
    let dest_path_br = match dest_path.parent() {
        Some(parent) => parent.join(format!("{}.br", source_file_name)),
        None => return,
    };
    let _ = fs::remove_file(dest_path_br);
}

pub(super) fn minify_js(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut string_char = '\0';
    let mut in_regex = false;

    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if c == '\\' {
                if let Some(next_c) = chars.next() {
                    out.push(next_c);
                }
            } else if c == string_char {
                in_string = false;
            }
        } else if in_regex {
            out.push(c);
            if c == '\\' {
                if let Some(next_c) = chars.next() {
                    out.push(next_c);
                }
            } else if c == '/' {
                in_regex = false;
            }
        } else {
            match c {
                '\'' | '"' | '`' => {
                    in_string = true;
                    string_char = c;
                    out.push(c);
                }
                '/' => {
                    match chars.peek() {
                        Some(&'/') => {
                            // Line comment
                            while let Some(&next_c) = chars.peek() {
                                if next_c == '\n' {
                                    break;
                                }
                                chars.next();
                            }
                        }
                        Some(&'*') => {
                            // Block comment
                            chars.next();
                            while let Some(next_c) = chars.next() {
                                if next_c == '*' {
                                    if let Some(&'/') = chars.peek() {
                                        chars.next();
                                        break;
                                    }
                                }
                            }
                        }
                        _ => {
                            out.push(c);
                            // Very basic regex literal detection:
                            // If we see a slash not preceded by a value-like character
                            // it's likely a regex. This is a heuristic.
                            if let Some(last_c) = out.trim_end().chars().last() {
                                if "(,=:[!&|?<>~;{+*-".contains(last_c) {
                                    in_regex = true;
                                }
                            }
                        }
                    }
                }
                ' ' | '\t' | '\r' => {
                    // Only push a single space, and only if we need it
                    if out.ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$') {
                        if let Some(&next_c) = chars.peek() {
                            if next_c.is_alphanumeric() || next_c == '_' || next_c == '$' {
                                out.push(' ');
                            }
                        }
                    }
                }
                '\n' => {
                    out.push('\n');
                    // skip following whitespace
                    while let Some(&next_c) = chars.peek() {
                        if next_c == ' ' || next_c == '\t' || next_c == '\r' {
                            chars.next();
                        } else {
                            break;
                        }
                    }
                }
                _ => out.push(c),
            }
        }
    }

    // final compacting: remove empty lines
    out.lines()
        .filter(|l| !l.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn cp_brotli(
    source_path: &PathBuf,
    dest_path: &PathBuf,
    exec: bool,
    compress: bool,
) -> Result<(), String> {
    fs::create_dir_all(
        dest_path
            .parent()
            .ok_or_else(|| format!("Destination has no parent directory: {:?}", dest_path))?,
    )
    .map_err(|err| format!("Cannot create parent directory for {:?}: {err}", dest_path))?;
    if source_path.extension().and_then(|s| s.to_str()) == Some("js") {
        if let Ok(content) = std::fs::read_to_string(source_path) {
            let minified = minify_js(&content);
            if let Err(e) = std::fs::write(dest_path, minified) {
                println!(
                    "Warning: could not write minified JS to {:?}: {}. Falling back to unminified copy.",
                    dest_path, e
                );
                cp(source_path, dest_path, exec)?;
            }
        } else {
            cp(source_path, dest_path, exec)?;
        }
    } else {
        cp(source_path, dest_path, exec)?;
    }

    if compress {
        brotli_compress(dest_path);
    } else {
        remove_brotli_artifact(dest_path);
    }
    Ok(())
}

const WASM_TARGET_TRIPLE: &str = "wasm32-unknown-unknown";
const WASM_TARGET_SPEC_FEATURES: &str = "+atomics,+bulk-memory,+mutable-globals";
const WASM_RUSTFLAGS_THREADED: &str = "-C codegen-units=1 -C debuginfo=0 -C link-arg=--export=__stack_pointer -C link-arg=--compress-relocations -C link-arg=--strip-debug -C link-arg=--shared-memory -C link-arg=--max-memory=4294967296 -C link-arg=--import-memory -C link-arg=--export=__wasm_init_tls -C link-arg=--export=__tls_size -C link-arg=--export=__tls_align -C link-arg=--export=__tls_base";
const WASM_RUSTFLAGS_SINGLE_THREADED: &str =
    "-C codegen-units=1 -C debuginfo=0 -C link-arg=--export=__stack_pointer -C link-arg=--compress-relocations -C link-arg=--strip-debug";

fn build_wasm_target_spec(cwd: &PathBuf, threaded: bool) -> Result<PathBuf, String> {
    let target_spec_dir = if threaded {
        cwd.join("target/makepad-wasm-target/threads")
    } else {
        cwd.join("target/makepad-wasm-target/single")
    };
    mkdir(&target_spec_dir)?;
    let target_spec_path = target_spec_dir.join(format!("{WASM_TARGET_TRIPLE}.json"));

    let mut target_spec = shell_env_cap(
        &[("RUSTC_BOOTSTRAP", "1")],
        cwd,
        "rustc",
        &[
            "-Z",
            "unstable-options",
            "--print",
            "target-spec-json",
            "--target",
            WASM_TARGET_TRIPLE,
        ],
    )?;

    if target_spec.contains("\"features\"") {
        return Err(
            "Built-in wasm target spec unexpectedly contains \"features\"; update cargo_makepad wasm target generation."
                .to_string(),
        );
    }

    if threaded {
        let insert_at = target_spec
            .rfind('}')
            .ok_or_else(|| "Unable to parse wasm target spec JSON from rustc".to_string())?;
        target_spec.insert_str(
            insert_at,
            &format!(",\n  \"features\": \"{WASM_TARGET_SPEC_FEATURES}\"\n"),
        );
    }

    fs::write(&target_spec_path, target_spec).map_err(|e| {
        format!(
            "Can't write wasm target spec {:?}: {:?}",
            target_spec_path, e
        )
    })?;
    Ok(target_spec_path)
}

/// A wasm build compiles std for its own target spec (`-Z build-std`) with the active toolchain,
/// whose unstable flags `RUSTC_BOOTSTRAP=1` enables, as the workspace does for its host builds.
/// That needs the toolchain's rust-src; cargo-makepad says so and installs nothing itself.
fn require_rust_src(cwd: &PathBuf) -> Result<(), String> {
    let sysroot = shell_env_cap(&[], cwd, "rustc", &["--print", "sysroot"])?;
    let std_src = PathBuf::from(sysroot.trim()).join("lib/rustlib/src/rust/library/std");
    if std_src.is_dir() {
        return Ok(());
    }
    Err(format!(
        "a wasm build compiles std from source, and the active toolchain has no rust-src ({} is missing): run `rustup component add rust-src`",
        std_src.display()
    ))
}

/// An optimisation level as Cargo's TOML writes it: `"z"`, `"s"` or a number.
fn opt_level_toml(level: &str) -> String {
    if level.bytes().all(|b| b.is_ascii_digit()) { level.to_string() } else { format!("\"{level}\"") }
}

fn build_rustc(
    config: WasmConfig, cwd: &PathBuf, profile: &str, args: &[String], cfgs: &[String],
    pack_env: &[(String, String)],
) -> Result<(), String> {
    let mut args_out = vec!["build".to_string()];
    // Offline hosts may have the wasm32 standard library installed without
    // the registry sources required to rebuild std. Threads need the custom target.
    if !config.threads && std::env::var_os("MAKEPAD_WASM_PREBUILT_STD").is_some_and(|s| s == "1") {
        println!("Using the installed {WASM_TARGET_TRIPLE} standard library");
        args_out.push(format!("--target={WASM_TARGET_TRIPLE}"));
    } else {
        require_rust_src(cwd)?;
        let spec = build_wasm_target_spec(cwd, config.threads)?;
        args_out.push(format!("--target={}", spec.display()));
        args_out.extend(["-Z", "json-target-spec", "-Z", "build-std=panic_abort,std"].map(String::from));
    }
    for arg in args {
        args_out.push(arg.clone());
    }
    // Size-optimised by default, through the profile (not RUSTFLAGS) so a
    // crate can be built for speed (`--opt-speed`).
    args_out.push("--config".to_string());
    args_out.push(format!("profile.{profile}.opt-level={}", opt_level_toml(config.opt_level)));
    if let Some(lto) = config.lto {
        args_out.push("--config".to_string());
        args_out.push(format!("profile.{profile}.lto=\"{lto}\""));
    }
    for name in config.opt_speed.unwrap_or("").split(',').filter(|n| !n.is_empty()) {
        args_out.push("--config".to_string());
        let (name, level) = name.split_once(':').unwrap_or((name, "3"));
        args_out.push(format!("profile.{profile}.package.\"{name}\".opt-level={}", opt_level_toml(level)));
    }
    let args_out_refs: Vec<&str> = args_out.iter().map(|arg| arg.as_str()).collect();

    let mut rustflags = if config.threads {
        WASM_RUSTFLAGS_THREADED
    } else {
        WASM_RUSTFLAGS_SINGLE_THREADED
    }
    .to_string();
    if config.no_location_detail {
        rustflags.push_str(" -Zlocation-detail=none");
    }
    if config.link_table {
        rustflags.push_str(" -C link-arg=--export-table -C link-arg=--growable-table");
    }
    for cfg in cfgs {
        rustflags.push_str(" --cfg ");
        rustflags.push_str(cfg);
    }
    // RUSTFLAGS replaces the workspace's `[build]` flags, so its empty `-Z allow-features=`
    // stays off this build: std's own crates need their features.
    let mut env = vec![("RUSTFLAGS", rustflags.as_str()), ("RUSTC_BOOTSTRAP", "1")];
    for (k, v) in pack_env {
        env.push((k.as_str(), v.as_str()));
    }
    // Let Makepad's explicit strip pass see custom sections so `--keep-names` can retain the
    // analysis module before the shipping module is stripped. The emitted production wasm is
    // still stripped below, and its standard code/data section bytes are unchanged.
    if profile == "small" && config.strip {
        env.push(("CARGO_PROFILE_SMALL_STRIP", "none"));
    }
    shell_env(&env, cwd, "cargo", &args_out_refs)
}

struct Collected {
    config: super::pack::PackConfig,
    dir: PathBuf,
    manifest: makepad_web_pack::manifest::Manifest,
    cfgs: Vec<String>,
    env: Vec<(String, String)>,
}

pub fn build(config: WasmConfig, args: &[String]) -> Result<WasmBuildResult, String> {
    if config.compare_compilers || config.compiler != Compiler::Rustc {
        if config.threads && config.compiler == Compiler::Trace { return Err("the Relax trace compiler requires --no-threads".into()); }
        if config.bindgen { return Err("Relax Wasm uses the Makepad web bridge and cannot use --bindgen".into()); }
    }
    let build_crate = get_build_crate_from_args(args)?;
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let build_bin = get_wasm_binary_name(build_crate, args)?;
    let profile = get_profile_from_args(args);
    let output = cwd.join(format!("target/makepad-wasm-app/{profile}/{build_crate}"));
    let build_dir = cargo_target_dir(&cwd)?.join(format!("{WASM_TARGET_TRIPLE}/{profile}"));

    // One collect run supplies exactly the same pack and coverage to both links.
    let mut report = super::pack::PackReport::default();
    let web_backend = config.web_backend;
    let collected = if let Some((preset, strict)) = config.pack {
        let config = super::pack::PackConfig::new(preset, strict);
        let (dir, manifest) = super::pack::collect(&cwd, build_crate, &build_bin, args, &mut report)?;
        let (cfgs, env) = super::pack::link_env(&config, &dir, &manifest, web_backend, &mut report);
        Some(Collected { config, dir, manifest, cfgs, env })
    } else { None };
    let (cfgs, env) = collected.as_ref().map(|c| (c.cfgs.as_slice(), c.env.as_slice())).unwrap_or_default();
    let mut compile = |compiler: Compiler| {
        let config = WasmConfig { compiler, ..config };
        // A separate linked artifact preserves Cargo's fingerprint and the
        // rustc build even if the second compiler fails.
        let linked_wasm = if compiler == Compiler::Rustc {
            build_rustc(config, &cwd, &profile, args, cfgs, env)?;
            build_dir.join(format!("{build_bin}.wasm"))
        } else {
            let dir = build_dir.join(compiler.name());
            mkdir(&dir)?;
            let path = dir.join(format!("{build_bin}.wasm"));
            relax::build_relax_wasm(config, &cwd, build_crate, args, cfgs, env, &path)?;
            path
        };
        let app_dir = if config.compare_compilers {
            output.join("compare").join(compiler.name())
        } else { output.clone() };
        let sizes = package(config, build_crate, &build_bin, &profile, args, &cwd, &build_dir, &linked_wasm,
            &app_dir, collected.as_ref(), &mut report)?;
        Ok::<_, String>((WasmBuildResult { app_dir }, sizes))
    };
    if !config.compare_compilers { return Ok(compile(config.compiler)?.0); }
    let (baseline, rustc) = compile(Compiler::Rustc)?;
    let alternative = if config.compiler == Compiler::Trace { Compiler::Trace } else { Compiler::Relax };
    let (candidate, relax) = compile(alternative)?;
    let suffix = if config.pack.is_some() { " + pack + br" } else { " + br" };
    let label = if alternative == Compiler::Trace { "Relax trace" } else { "Relax Wasm" };
    let (Some(rustc), Some(relax)) = (rustc, relax) else { return Err("missing Wasm comparison measurements".into()); };
    print_compiler_comparison_table(&rustc, &relax,
        &format!("rustc -Oz{suffix}"), &format!("{label}{suffix}"));
    Ok(if config.compiler == Compiler::Rustc { baseline } else { candidate })
}

fn package(
    config: WasmConfig, build_crate: &str, build_bin: &str, profile: &str, args: &[String], cwd: &PathBuf,
    build_dir: &PathBuf, linked_wasm: &Path, app_dir: &PathBuf, collected: Option<&Collected>,
    pack_report: &mut super::pack::PackReport,
) -> Result<Option<CompilerSizes>, String> {
    // Read and validate the application contract immediately after linking. Later size/strip
    // passes intentionally remove custom sections from the shipping wasm.
    let font_manifest = FontAssetManifest::from_wasm_file(linked_wasm)?;
    let trimmed = collected.filter(|p| p.config.options.preset != makepad_web_pack::pack::PackPreset::Full);
    let font_manifest = match trimmed {
        Some(pack) => super::pack::package_fonts(font_manifest, &pack.manifest)?,
        None => font_manifest,
    };
    // A previous comparison may live beneath a normal package. Its fonts
    // are not inputs to this build, and the two outputs must stay runnable.
    if app_dir.join("compare").is_dir() {
        for entry in fs::read_dir(app_dir).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            if entry.file_name() != "compare" { remove_existing_fonts(&entry.path())?; }
        }
    } else {
        remove_existing_fonts(app_dir)?;
    }
    let mut font_package = FontPackage::new(&font_manifest);

    let build_crate_dir = get_crate_dir(build_crate)?;
    let local_resources_path = build_crate_dir.join("resources");

    if local_resources_path.is_dir() {
        // The app resolves `self://` through the module path of the code that names the
        // resource: for a bin target that is the BIN name (`files`), for code in the package's
        // library the LIBRARY name (`makepad_app_route` for bin `route`). Package under both
        // when they differ, or a lib+bin app's own icons 404 on the web.
        let underscore_build_bin = build_bin.replace('-', "_");
        let underscore_lib = build_crate.replace('-', "_");
        let mut names = vec![underscore_build_bin];
        if !names.contains(&underscore_lib) {
            names.push(underscore_lib);
        }
        for name in names {
            let dst_dir = app_dir.join(&name).join("resources");
            font_package.copy_tree_filtered(
                &local_resources_path,
                &dst_dir,
                &format!("{name}/resources"),
                no_skip,
                |dest_path| {
                    let dest_path = dest_path.to_path_buf();
                    if config.brotli {
                        brotli_compress(&dest_path);
                    } else {
                        remove_brotli_artifact(&dest_path);
                    }
                    Ok(())
                },
            )?;
        }
    }
    let resources = get_crate_dep_dirs(build_crate, build_dir, WASM_TARGET_TRIPLE, args);
    // The web runtime's sources and where they are packaged (`--pack`
    // strips their unused sections before minifying).
    let mut runtime_js: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (name, dep_dir) in resources.iter() {
        // alright we need special handling for makepad-wasm-bridge
        // and makepad-platform
        if name == "makepad-wasm-bridge" {
            runtime_js.push((dep_dir.join("src/wasm_bridge.js"), app_dir.join("makepad_wasm_bridge/wasm_bridge.js")));
            cp_brotli(
                &dep_dir.join("src/wasm_bridge.js"),
                &app_dir.join("makepad_wasm_bridge/wasm_bridge.js"),
                false,
                config.brotli,
            )?;
        }
        if name == "makepad-platform" {
            runtime_js.push((
                dep_dir.join("src/os/web/a11y.js"),
                app_dir.join("makepad_platform/a11y.js"),
            ));
            cp_brotli(
                &dep_dir.join("src/os/web/a11y.js"),
                &app_dir.join("makepad_platform/a11y.js"),
                false,
                config.brotli,
            )?;
            runtime_js.push((dep_dir.join("src/os/web/web.js"), app_dir.join("makepad_platform/web.js")));
            runtime_js.push((dep_dir.join("src/os/web/web_gl.js"), app_dir.join("makepad_platform/web_gl.js")));
            cp_brotli(
                &dep_dir.join("src/os/web/web_gl.js"),
                &app_dir.join("makepad_platform/web_gl.js"),
                false,
                config.brotli,
            )?;
            // The WebGPU driver (web_gl.js imports it).
            runtime_js.push((dep_dir.join("src/os/web/web_gpu.js"), app_dir.join("makepad_platform/web_gpu.js")));
            cp_brotli(
                &dep_dir.join("src/os/web/web_gpu.js"),
                &app_dir.join("makepad_platform/web_gpu.js"),
                false,
                config.brotli,
            )?;

            // Single-threaded audio uses the FIFO worklet embedded in web.js.
            // Drop old siblings too when repacking into the same directory.
            let runtime_file = |name: &str, include: bool| -> Result<(), String> {
                let path = app_dir.join("makepad_platform").join(name);
                if include {
                    cp_brotli(&dep_dir.join("src/os/web").join(name), &path, false, config.brotli)
                } else {
                    remove_brotli_artifact(&path);
                    match fs::remove_file(&path) {
                        Ok(()) => Ok(()),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                        Err(e) => Err(format!("Cannot remove {path:?}: {e}")),
                    }
                }
            };
            let workers = config.threads || trimmed.is_none();
            runtime_file("audio_worklet.js", workers)?;
            runtime_file("auto_reload.js", config.hot_reload || trimmed.is_none())?;
            if workers && config.bindgen {
                let jsfile = dep_dir.join("src/os/web/web_worker.js");
                let js = std::fs::read_to_string(&jsfile)
                    .map_err(|e| format!("Unable to find web.js {e:?}"))?;
                let tmp = build_dir.join("web_worker.js");
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .create(true)
                    .open(&tmp)
                    .unwrap();
                file.write(format!("import init from '../bindgen.js';\n{js}").as_bytes())
                    .unwrap();
                cp_brotli(
                    &tmp,
                    &app_dir.join("makepad_platform/web_worker.js"),
                    false,
                    config.brotli,
                )?;
            } else {
                runtime_file("web_worker.js", workers)?;
            }

            cp_brotli(
                &dep_dir.join("src/os/web/web.js"),
                &app_dir.join("makepad_platform/web.js"),
                false,
                config.brotli,
            )?;

            cp_brotli(
                &dep_dir.join("src/os/web/full_canvas.css"),
                &app_dir.join("makepad_platform/full_canvas.css"),
                false,
                config.brotli,
            )?;
        }
        let name = name.replace("-", "_");
        let resources_path = dep_dir.join("resources");

        if resources_path.is_dir() {
            let dst_dir = app_dir.join(&name).join("resources");
            font_package.copy_tree_filtered(
                &resources_path,
                &dst_dir,
                &format!("{name}/resources"),
                no_skip,
                |dest_path| {
                    let dest_path = dest_path.to_path_buf();
                    if config.brotli {
                        brotli_compress(&dest_path);
                    } else {
                        remove_brotli_artifact(&dest_path);
                    }
                    Ok(())
                },
            )?;
        }
    }
    font_package.finish()?.print();
    if let Some(Collected { config: pack, dir, manifest, .. }) = collected {
        super::pack::subset_fonts(&app_dir, pack, manifest, config.brotli, pack_report)?;
        let needed = manifest.js.keys().cloned().collect();
        let mut stripped = pack.options.js_stripped_for(&needed, pack.strict);
        if !config.threads && trimmed.is_some() {
            stripped.push("threads".into());
        }
        super::pack::strip_js(&runtime_js, &stripped, config.brotli, pack_report)?;
        let profile = super::pack::crate_profile(&fs::read(&linked_wasm).unwrap_or_default());
        let name = if config.compare_compilers { format!("linked-profile-{}.txt", config.compiler.name()) }
            else { "linked-profile.txt".into() };
        fs::write(dir.join(name), profile).map_err(|e| e.to_string())?;
    }
    // The linked wasm's code by crate, beside the package (it is named:
    // the shipped one is stripped).
    if config.size_report && config.pack.is_none() {
        let path = cwd.join(format!("target/makepad-wasm-app/{profile}/{build_crate}.profile.txt"));
        let _ = fs::write(path, super::pack::crate_profile(&fs::read(&linked_wasm).unwrap_or_default()));
    }
    let wasm_source = if config.bindgen {
        shell(
            build_dir.as_path(),
            "wasm-bindgen",
            &[
                &format!("{build_bin}.wasm"),
                "--out-dir=.",
                "--out-name=bindgen",
                "--target=web",
                "--no-typescript",
            ],
        )?;
        let jsfile = build_dir.join("bindgen.js");
        let patched = std::fs::read_to_string(&jsfile)
            .map_err(|e| format!("Unable to find wasm-bidngen generated file {e:?}"))?
            .replace("import * as __wbg_star0 from 'env';", "")
            .replace("imports['env'] = __wbg_star0;", "")
            .replace("return wasm;\n}", "return instance;\n}")
            .replace(
                "__wbg_init(module_or_path, memory) {",
                "__wbg_init(module_or_path, env) {let memory;",
            )
            .replace(
                "__wbg_init(module_or_path) {",
                "__wbg_init(module_or_path, env) {let memory;",
            )
            .replace(
                "imports = __wbg_get_imports();",
                "imports = __wbg_get_imports(); imports.env = env;",
            )
            .replace(
                "const imports=__wbg_get_imports(memory);",
                "const imports=__wbg_get_imports(memory);imports.env=env;",
            )
            .replace(
                "const imports = __wbg_get_imports(memory);",
                "const imports = __wbg_get_imports(memory); imports.env = env;",
            );
        let patched = patched
            .lines()
            .filter(|line| {
                let trimmed = line.trim();
                let is_env_import = (trimmed.starts_with("import * as __wbg_star")
                    || trimmed.starts_with("import*as import")
                    || trimmed.starts_with("import * as import"))
                    && (trimmed.contains("from 'env'")
                        || trimmed.contains("from\"env\"")
                        || trimmed.contains("from \"env\""));
                let is_env_mapping = (trimmed.starts_with("\"env\":")
                    || trimmed.starts_with("'env':"))
                    && trimmed.contains("import");
                !is_env_import && !is_env_mapping
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&jsfile)
            .unwrap()
            .write(patched.as_bytes())
            .unwrap();
        cp_brotli(&jsfile, &app_dir.join("bindgen.js"), false, config.brotli)?;

        build_dir.join("bindgen_bg.wasm")
    } else {
        linked_wasm.to_path_buf()
    };

    let named_wasm_dest = app_dir.join(format!("{}.names.wasm", build_bin));
    let mut data = fs::read(&wasm_source)
        .map_err(|_| format!("Cannot read wasm file {:?}", wasm_source))?;
    // `--pack`: the registrations of the script modules the run never used
    // go, with what only they reached.
    if let Some(Collected { manifest, .. }) = collected {
        if let Some(stripped) = super::pack::strip_modules(&data, manifest, config.strip, pack_report)? {
            data = stripped;
        }
    }
    if config.keep_names {
        fs::write(&named_wasm_dest, &data)
            .map_err(|error| format!("Can't write named wasm {:?}: {error}", named_wasm_dest))?;
        println!("Kept named analysis wasm: {:?}", named_wasm_dest);
    } else {
        let _ = fs::remove_file(&named_wasm_dest);
        remove_brotli_artifact(&named_wasm_dest);
    }
    // A threaded build's waits spin on the threads that may not block (the
    // browser's main thread, an audio worklet), and its bulk memory ops stay
    // in bounds where an engine misses another thread's growth: wasm_strip's
    // `waits` and `bulk`.
    let data = wasm_guard_shared_memory(&data).map_err(|e| format!("Cannot guard the shared memory of {:?}: {e}", wasm_source))?;
    let mut symbols = None;
    let panic_trap = config.panic_trap == Some(true);
    let mut output = if config.optimize_size || panic_trap {
        let report = wasm_size_report(&data)
            .map_err(|_| format!("Cannot parse wasm {:?}", wasm_source))?;
        print_wasm_size_report(&report);
        let opts = OptimizeOptions {
            panic_trap,
            symbols: panic_trap,
            // One copy of identical functions makes a script loop 10% slower in V8, but not in a
            // production build's code (thin LTO, the script VM at `s`).
            merge: config.production,
            ..OptimizeOptions::default()
        };
        match wasm_optimize_checked(&data, &opts) {
            Ok((bytes, report)) => {
                print!("{}", report.to_text());
                symbols = report.symbols;
                bytes
            }
            Err(error) => {
                println!("wasm optimize: only stripped ({error})");
                wasm_strip_custom_sections(&data)
                    .map_err(|_| format!("Cannot parse wasm {:?}", wasm_source))?
            }
        }
    } else if config.strip {
        wasm_strip_custom_sections(&data)
            .map_err(|_| format!("Cannot parse wasm {:?}", wasm_source))?
    } else {
        data
    };

    // The symbol file's offsets are this module's: a later pass that rewrites it takes them away.
    let symbols = symbols.map(|text| (content_hash_hex(&output), text));
    let mut output_br = None;
    if config.wasm_opt {
        let mut optimized = try_wasm_opt(&output, cwd, &[]);
        if optimized != output {
            if config.production && config.brotli {
                // Binaryen's module is smaller and often compresses worse: ship the smaller download.
                let plain_br = makepad_web_pack::brotli(&output);
                let br = optimize_brotli(&mut optimized, cwd);
                println!("wasm-opt: {} bytes Brotli q11 without it, {} with", plain_br.len(), br.len());
                output_br = Some(if br.len() < plain_br.len() { output = optimized; br } else { plain_br });
            } else {
                output = optimized;
            }
        }
    }
    if config.size_report && config.brotli && (config.split || config.split_functions) {
        println!("Unsplit {} wasm: {} bytes, {} bytes Brotli q11", config.compiler.name(),
            output.len(), output_br.as_ref().map_or_else(|| makepad_web_pack::brotli(&output).len(), Vec::len));
    }
    // Package artifacts carry a content hash in their name so a re-upload is a new URL and
    // `immutable` caching is correct; drop the previous build's set first.
    remove_package_artifacts(app_dir, build_bin);

    // An app can supply a self-contained ES module whose default export creates
    // the page's MessagePort. Keep app code outside the runtime section stripper.
    let shim = build_crate_dir.join("src/web_host_shim.js");
    let host_bridge_path = match fs::read(&shim) {
        Ok(bytes) => {
            let name = format!("{build_bin}.host.{}.js", content_hash_hex(&bytes));
            let dest = app_dir.join(&name);
            super::pack::write_with_brotli(&dest, &bytes, config.brotli)?;
            runtime_js.push((shim, dest));
            Some(format!("./{name}"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("Cannot read {}: {e}", shim.display())),
    };

    // `--split` implies function splitting as part of the higher-level split pipeline.
    let split_functions_enabled = config.split || config.split_functions;

    // Function splitting: split large functions into primary (stubs) + secondary (real bodies)
    let mut defer_secondary_wasm = false;
    let mut secondary_sizes = None;
    let mut auto_split_outcome = AutoSplitOutcome::NotAttempted;
    let secondary_wasm_path = if split_functions_enabled {
        if config.bindgen {
            return Err(if config.split {
                "--split is not supported together with --bindgen".to_string()
            } else {
                "--split-functions is not supported together with --bindgen".to_string()
            });
        }
        let result = if config.split_auto && config.split {
            let cold_result = wasm_split_functions_cold(&output).map_err(|e| {
                format!(
                    "Cannot auto split wasm functions {:?}: {:?}",
                    wasm_source, e
                )
            })?;
            if cold_result.split_count > 0 && cold_result.primary_wasm.len() < output.len() {
                defer_secondary_wasm = true;
                auto_split_outcome = AutoSplitOutcome::Deferred;
                cold_result
            } else {
                let fallback = wasm_split_functions_for_startup(&output, config.split_functions_threshold)
                    .map_err(|e| {
                        format!("Cannot split wasm functions {:?}: {:?}", wasm_source, e)
                    })?;
                if fallback.split_count > 0 {
                    auto_split_outcome = AutoSplitOutcome::StartupPathFallback;
                }
                fallback
            }
        } else {
            wasm_split_functions(&output, config.split_functions_threshold)
                .map_err(|e| format!("Cannot split wasm functions {:?}: {:?}", wasm_source, e))?
        };
        if result.split_count == 0 {
            if config.split_auto && config.split {
                println!(
                    "Function split: no selectable functions found for automatic split, skipping"
                );
            } else {
                println!(
                    "Function split: no functions above threshold ({} bytes), skipping",
                    config.split_functions_threshold
                );
            }
            None
        } else {
            if config.split_auto && config.split {
                println!(
                    "Function split: {} of {} functions split (automatic mode)",
                    result.split_count, result.total_functions
                );
                match auto_split_outcome {
                    AutoSplitOutcome::Deferred => {
                        println!("  mode: cold-first split, secondary deferred");
                    }
                    AutoSplitOutcome::StartupPathFallback => {
                        println!("  mode: automatic fallback split, secondary remains on the startup path");
                    }
                    AutoSplitOutcome::NotAttempted => {}
                }
            } else {
                println!(
                    "Function split: {} of {} functions split (threshold: {} bytes)",
                    result.split_count, result.total_functions, config.split_functions_threshold
                );
            }
            // After startup splitting the private callees and patch targets
            // have their own call graph and no per-slot exports to preserve.
            let mut secondary = result.secondary_wasm;
            let mut secondary_br = None;
            if config.wasm_opt && config.production && trimmed.is_some()
                && matches!(auto_split_outcome, AutoSplitOutcome::StartupPathFallback)
            {
                if config.brotli {
                    secondary_br = Some(optimize_brotli(&mut secondary, cwd));
                } else {
                    let folded = try_wasm_opt(&secondary, cwd, FOLD_PASSES);
                    if folded.len() < secondary.len() { secondary = folded; }
                }
            }
            println!("  primary:   {} bytes", result.primary_wasm.len());
            println!("  secondary: {} bytes", secondary.len());
            output = result.primary_wasm;
            output_br = None;
            let secondary_name = format!(
                "{}.secondary.{}.wasm",
                build_bin,
                content_hash_hex(&secondary)
            );
            let secondary_wasm_dest = app_dir.join(&secondary_name);
            fs::write(&secondary_wasm_dest, &secondary)
                .map_err(|e| format!("Can't write file {:?} {:?}", secondary_wasm_dest, e))?;
            if let Some(br) = secondary_br {
                secondary_sizes = Some((secondary.len(), write_brotli(&secondary_wasm_dest, &br)));
            } else if config.brotli {
                secondary_sizes = Some((secondary.len(), brotli_compress(&secondary_wasm_dest)));
            }
            Some(format!("./{secondary_name}"))
        }
    } else {
        None
    };

    let mut split_data_bytes = None;
    let mut split_brotli_bytes = None;
    let split_data_path = if config.split {
        if config.bindgen {
            return Err("--split is not supported together with --bindgen".to_string());
        }
        let split = wasm_split_data_segments(&output)
            .map_err(|_| format!("Cannot split wasm data section {:?}", wasm_source))?;
        print_wasm_split_report(
            split.primary_wasm.len(),
            split.split_data.len(),
            split.segment_count,
        );
        output = split.primary_wasm;
        output_br = None;
        if split.split_data.is_empty() {
            None
        } else {
            split_data_bytes = Some(split.split_data.len());
            let split_data_name = format!(
                "{}.data.{}.bin",
                build_bin,
                content_hash_hex(&split.split_data)
            );
            let split_data_dest = app_dir.join(&split_data_name);
            fs::write(&split_data_dest, &split.split_data)
                .map_err(|e| format!("Can't write file {:?} {:?} ", split_data_dest, e))?;
            if config.brotli {
                split_brotli_bytes = Some(brotli_compress(&split_data_dest));
            }
            Some(format!("./{split_data_name}"))
        }
    } else {
        None
    };

    let output_hash = content_hash_hex(&output);
    let symbols_name = if config.compare_compilers { format!("{build_crate}.{}.symbols.txt", config.compiler.name()) }
        else { format!("{build_crate}.symbols.txt") };
    let symbols_path = cwd.join(format!("target/makepad-wasm-app/{profile}/{symbols_name}"));
    match symbols {
        Some((hash, text)) if hash == output_hash => {
            fs::write(&symbols_path, text).map_err(|e| format!("Can't write {symbols_path:?}: {e}"))?;
            println!("Panics trap without a message; what each said, by the trap's code offset: {}", symbols_path.display());
        }
        other => {
            if other.is_some() {
                println!("No symbol file: wasm-opt or a split rewrote the module after its panics became traps");
            }
            let _ = fs::remove_file(&symbols_path);
        }
    }
    let wasm_name = format!("{build_bin}.{output_hash}");
    let wasm_dest = app_dir.join(format!("{wasm_name}.wasm"));
    fs::write(&wasm_dest, output)
        .map_err(|e| format!("Can't write file {:?} {:?} ", wasm_dest, e))?;
    let wasm_bytes = fs::metadata(&wasm_dest)
        .map_err(|e| format!("Can't stat file {:?} {:?} ", wasm_dest, e))?
        .len() as usize;
    let wasm_brotli_bytes = if let Some(br) = output_br {
        Some(write_brotli(&wasm_dest, &br))
    } else if config.brotli {
        Some(brotli_compress(&wasm_dest))
    } else {
        remove_brotli_artifact(&wasm_dest);
        None
    };
    // generate html file
    let index_path = app_dir.join("index.html");
    let html = generate_html(
        &wasm_name,
        split_data_path.as_deref(),
        secondary_wasm_path.as_deref(),
        defer_secondary_wasm,
        host_bridge_path.as_deref(),
        &config,
    );
    fs::write(&index_path, &html.as_bytes())
        .map_err(|e| format!("Can't write {:?} {:?} ", index_path, e))?;
    if config.brotli {
        brotli_compress(&index_path);
    } else {
        remove_brotli_artifact(&index_path);
    }
    if let Some(wasm_brotli_bytes) = wasm_brotli_bytes {
        print_brotli_size_report(
            wasm_bytes,
            wasm_brotli_bytes,
            split_data_bytes,
            split_brotli_bytes,
            secondary_sizes,
        );
    }
    if config.size_report {
        let config_id = if config.production {
            format!("production/{profile}")
        } else {
            profile.to_string()
        };
        print_package_size_report(build_bin, &config_id, &wasm_dest,
            split_data_path.as_deref(), secondary_wasm_path.as_deref())?;
    }
    println!("Created wasm package: {:?}", app_dir);
    if config.threads {
        println!("Copy this directory to any webserver, and serve with atleast these headers:");
        println!("Cross-Origin-Embedder-Policy: require-corp");
        println!("Cross-Origin-Opener-Policy: same-origin");
    } else {
        println!("Copy this directory to any webserver.");
        println!("This single-threaded wasm build does not require COOP/COEP headers.");
    }
    println!("Files need to be served with these mime types: ");
    println!("*.html => text/html");
    println!("*.wasm => application/wasm");
    println!("*.css => text/css");
    println!("*.js => text/javascript");
    println!("*.ttf => application/ttf");
    println!("*.png => image/png");
    println!("*.glb => data/binary");
    println!("*.jpg => image/jpg");
    println!("*.svg => image/svg+xml");
    println!("*.md => text/markdown");
    println!("*.bin => application/octet-stream");
    config.compare_compilers.then(|| CompilerSizes::read(
        linked_wasm, &wasm_dest, split_data_path.as_deref(), secondary_wasm_path.as_deref(),
        defer_secondary_wasm, &runtime_js, &font_manifest,
    )).transpose()
}

pub fn run(config: WasmConfig, args: &[String]) -> Result<(), String> {
    let build_crate = get_build_crate_from_args(args)?.to_string();
    let profile = get_profile_from_args(args);
    let workspace_root = std::env::current_dir()
        .map_err(|err| format!("failed to resolve workspace root: {}", err))?;
    let build_dir = workspace_root.join(format!("target/{WASM_TARGET_TRIPLE}/{profile}"));
    let port = config.port.unwrap_or(8010);
    let mut run_config = config;
    run_config.hot_reload = true;

    let result = build(run_config, args)?;
    let hot_reload_plan = collect_wasm_hot_reload_watch_plan(&build_crate, &build_dir, args);
    let mut ownership_guard = WasmServerOwnershipGuard::prepare(
        &workspace_root,
        &build_crate,
        &profile,
        port,
        config.lan,
    )?;
    let rebuild_plan = WasmRebuildPlan {
        config: run_config,
        args: args.to_vec(),
    };
    start_wasm_server(
        result.app_dir,
        config.lan,
        port,
        config.threads,
        hot_reload_plan,
        rebuild_plan,
        &mut ownership_guard,
    )?;
    Ok(())
}

fn from_hex_digit(v: u8) -> Option<u8> {
    match v {
        b'0'..=b'9' => Some(v - b'0'),
        b'a'..=b'f' => Some(v - b'a' + 10),
        b'A'..=b'F' => Some(v - b'A' + 10),
        _ => None,
    }
}

fn decode_query_component(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) =
                    (from_hex_digit(bytes[i + 1]), from_hex_digit(bytes[i + 2]))
                {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            value => {
                out.push(value);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn collect_wasm_hot_reload_watch_plan(
    build_crate: &str,
    build_dir: &Path,
    args: &[String],
) -> Option<WasmHotReloadPlan> {
    let mut crate_roots = BTreeMap::<String, PathBuf>::new();
    let build_crate_dir = get_crate_dir(build_crate).ok()?;
    crate_roots.insert(build_crate.to_string(), build_crate_dir);

    for (name, path) in get_crate_dep_dirs(build_crate, build_dir, WASM_TARGET_TRIPLE, args) {
        if should_watch_wasm_crate(build_crate, &name) {
            crate_roots.entry(name).or_insert(path);
        }
    }

    let mut roots = BTreeMap::<String, WatchRoot>::new();
    let mut files_by_root = HashMap::<String, Vec<String>>::new();
    let mut initial_contents = HashMap::<String, String>::new();
    let mut initial_script_mod_bodies = HashMap::<String, Vec<String>>::new();

    for (name, crate_dir) in crate_roots {
        if !should_watch_wasm_crate(build_crate, &name) {
            continue;
        }

        let files = collect_script_mod_files_in_crate(&crate_dir);
        if files.is_empty() {
            continue;
        }

        let mount = normalize_path_string(&crate_dir);
        roots.entry(mount.clone()).or_insert_with(|| WatchRoot {
            mount: mount.clone(),
            path: crate_dir.clone(),
        });

        for file_name in files {
            let Ok(content) = fs::read_to_string(&file_name) else {
                continue;
            };
            let script_mod_bodies = extract_script_mod_bodies_from_rust_file(&content)
                .unwrap_or_else(|_| vec![content.clone()]);
            initial_contents.entry(file_name.clone()).or_insert(content);
            initial_script_mod_bodies
                .entry(file_name.clone())
                .or_insert(script_mod_bodies);
            files_by_root
                .entry(mount.clone())
                .or_default()
                .push(file_name);
        }
    }

    if initial_contents.is_empty() {
        return None;
    }

    for files in files_by_root.values_mut() {
        files.sort();
        files.dedup();
    }

    Some(WasmHotReloadPlan {
        roots: roots.into_values().collect(),
        files_by_root,
        initial_contents,
        initial_script_mod_bodies,
    })
}

fn should_watch_wasm_crate(build_crate: &str, crate_name: &str) -> bool {
    crate_name == build_crate
        || !matches!(
            crate_name,
            "makepad-platform" | "makepad-script" | "makepad-draw"
        )
}

fn collect_script_mod_files_in_crate(crate_dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    collect_script_mod_files_recursive(crate_dir, &mut files);
    files.sort();
    files.dedup();
    files
}

fn collect_script_mod_files_recursive(dir: &Path, files: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == "target" || name == ".git" {
                continue;
            }
            collect_script_mod_files_recursive(&path, files);
            continue;
        }

        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }

        let Ok(source) = fs::read_to_string(&path) else {
            continue;
        };
        if source.contains("script_mod!") {
            files.push(normalize_path_string(&path));
        }
    }
}

fn start_wasm_hot_reload_watcher(
    plan: WasmHotReloadPlan,
    tx: mpsc::Sender<WasmHotReloadCommand>,
) -> Option<WasmHotReloadWatcher> {
    let watched_file_count = plan.initial_contents.len();
    let root_count = plan.roots.len();
    let file_map = Arc::new(plan.files_by_root);
    let file_cache = Arc::new(Mutex::new(plan.initial_contents));
    let script_mod_body_cache = Arc::new(Mutex::new(plan.initial_script_mod_bodies));

    match FileSystemWatcher::start(plan.roots, {
        let file_map = Arc::clone(&file_map);
        let file_cache = Arc::clone(&file_cache);
        let script_mod_body_cache = Arc::clone(&script_mod_body_cache);
        move |event| {
            forward_hot_reload_fs_event(
                event.mount,
                event.path,
                &file_map,
                &file_cache,
                &script_mod_body_cache,
                &tx,
            );
        }
    }) {
        Ok(watcher) => {
            println!(
                "Watching {} hotpatchable script_mod source files across {} crate roots",
                watched_file_count, root_count
            );
            Some(WasmHotReloadWatcher { _watcher: watcher })
        }
        Err(err) => {
            eprintln!("hot reload watcher unavailable: {}", err);
            None
        }
    }
}

fn forward_hot_reload_fs_event(
    mount: String,
    path: PathBuf,
    files_by_root: &HashMap<String, Vec<String>>,
    file_cache: &Mutex<HashMap<String, String>>,
    script_mod_body_cache: &Mutex<HashMap<String, Vec<String>>>,
    tx: &mpsc::Sender<WasmHotReloadCommand>,
) {
    let changed_path = normalize_path_string(&path);
    let is_hot_file = files_by_root
        .get(&mount)
        .is_some_and(|files| files.iter().any(|file| file == &changed_path));
    let candidates = if is_hot_file {
        vec![changed_path]
    } else {
        files_by_root.get(&mount).cloned().unwrap_or_default()
    };

    if candidates.is_empty() {
        return;
    }

    let Ok(mut cache) = file_cache.lock() else {
        return;
    };
    let Ok(mut body_cache) = script_mod_body_cache.lock() else {
        return;
    };

    for file_name in candidates {
        let Ok(content) = fs::read_to_string(&file_name) else {
            continue;
        };
        if cache
            .get(&file_name)
            .is_some_and(|previous| previous == &content)
        {
            continue;
        }
        cache.insert(file_name.clone(), content.clone());
        let next_bodies = extract_script_mod_bodies_from_rust_file(&content)
            .unwrap_or_else(|_| vec![content.clone()]);
        let previous_bodies = body_cache.get(&file_name).cloned().unwrap_or_default();
        body_cache.insert(file_name.clone(), next_bodies.clone());

        if next_bodies != previous_bodies {
            let _ = tx.send(WasmHotReloadCommand::LiveChange { file_name, content });
        } else {
            let _ = tx.send(WasmHotReloadCommand::Rebuild);
        }
        return;
    }

    if !is_hot_file && should_trigger_wasm_rebuild(&path) {
        let _ = tx.send(WasmHotReloadCommand::Rebuild);
    }
}

fn broadcast_hot_reload_event(
    event: WasmHotReloadEvent,
    watch_clients: &mut HashMap<u64, mpsc::Sender<WebSocketOut>>,
) {
    let payload = event.serialize_json().into_bytes();
    let stale_clients: Vec<u64> = watch_clients
        .iter()
        .filter_map(|(web_socket_id, sender)| {
            sender.send(WebSocketOut::Binary(payload.clone())).err().map(|_| *web_socket_id)
        })
        .collect();
    for web_socket_id in stale_clients {
        watch_clients.remove(&web_socket_id);
    }
}

fn make_hot_reload_event(kind: &str) -> WasmHotReloadEvent {
    WasmHotReloadEvent {
        kind: kind.to_string(),
        file_name: String::new(),
        content: String::new(),
    }
}

fn rebuild_wasm_app(
    plan: &WasmRebuildPlan,
    watch_clients: &mut HashMap<u64, mpsc::Sender<WebSocketOut>>,
) {
    broadcast_hot_reload_event(make_hot_reload_event("build_start"), watch_clients);
    println!("Wasm hot reload fallback: rebuilding app");
    match build(plan.config, &plan.args) {
        Ok(_) => {
            println!("Wasm hot reload fallback: rebuild complete");
            broadcast_hot_reload_event(make_hot_reload_event("reload"), watch_clients);
        }
        Err(err) => {
            eprintln!("Wasm hot reload fallback: rebuild failed: {}", err);
        }
    }
}

fn should_trigger_wasm_rebuild(path: &Path) -> bool {
    if path.components().any(|component| {
        let part = component.as_os_str().to_string_lossy();
        part == "target" || part == ".git"
    }) {
        return false;
    }

    let Some(file_name) = path.file_name().map(|name| name.to_string_lossy()) else {
        return false;
    };
    if file_name.starts_with('.')
        || file_name == "4913"
        || file_name.ends_with('~')
        || file_name.ends_with(".swp")
        || file_name.ends_with(".tmp")
        || file_name.ends_with(".orig")
    {
        return false;
    }

    match path.extension().and_then(|ext| ext.to_str()) {
        Some(ext) => matches!(
            ext,
            "rs" | "toml"
                | "js"
                | "css"
                | "html"
                | "md"
                | "svg"
                | "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "glb"
                | "ttf"
                | "otf"
                | "woff"
                | "woff2"
                | "bin"
                | "ron"
        ),
        None => false,
    }
}

fn normalize_path_string(path: &Path) -> String {
    let path = if path.exists() {
        path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    normalize_path(&path).to_string_lossy().replace('\\', "/")
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            std::path::Component::RootDir => out.push(comp.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            std::path::Component::Normal(part) => out.push(part),
        }
    }
    out
}

fn extract_script_mod_bodies_from_rust_file(source: &str) -> Result<Vec<String>, String> {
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
                        extracted.push(source[j + 1..end].to_string());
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

fn skip_non_code_segment(bytes: &[u8], i: usize) -> Result<Option<usize>, String> {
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
    Err("wasm hot reload hit an unclosed delimiter while scanning Rust source".to_string())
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
    Err("wasm hot reload hit an unterminated raw string".to_string())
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
    Err("wasm hot reload hit an unterminated string literal".to_string())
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
    Err("wasm hot reload hit an unterminated block comment".to_string())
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

fn start_wasm_server(
    root: PathBuf,
    lan: bool,
    port: u16,
    threaded: bool,
    hot_reload_plan: Option<WasmHotReloadPlan>,
    rebuild_plan: WasmRebuildPlan,
    ownership_guard: &mut WasmServerOwnershipGuard,
) -> Result<(), String> {
    let net = NetworkRuntime::new(NetworkConfig::default());
    let addr = if lan {
        SocketAddr::new("0.0.0.0".parse().unwrap(), port)
    } else {
        SocketAddr::new("127.0.0.1".parse().unwrap(), port)
    };
    println!("Starting webserver on http://{:?}", addr);
    let (tx_request, rx_request) = mpsc::channel::<HttpServerRequest>();
    let (tx_hot_reload, rx_hot_reload) = mpsc::channel::<WasmHotReloadCommand>();

    let _listen_thread = net.start_http_server(HttpServer {
        listen_address: addr,
        post_max_size: 1024 * 1024,
        post_max_size_overrides: Vec::new(),
        pre_admit_posts: false,
        client_ip_resolver: None,
        trusted_proxy: None,
        allowed_methods: None,
        request: tx_request,
    });
    if _listen_thread.is_none() {
        return Err(format!("failed to bind wasm webserver on {}", addr));
    }
    ownership_guard.activate()?;

    let hot_reload_watcher =
        hot_reload_plan.and_then(|plan| start_wasm_hot_reload_watcher(plan, tx_hot_reload));

    let loop_thread = std::thread::spawn(move || {
        let _hot_reload_watcher = hot_reload_watcher;
        let mut watch_clients = HashMap::<u64, mpsc::Sender<WebSocketOut>>::new();
        let rebuild_plan = rebuild_plan;
        let mut rebuild_queued = false;

        loop {
            let mut pending_live_changes = Vec::<(String, String)>::new();
            while let Ok(command) = rx_hot_reload.try_recv() {
                match command {
                    WasmHotReloadCommand::LiveChange { file_name, content } => {
                        pending_live_changes.push((file_name, content));
                    }
                    WasmHotReloadCommand::Rebuild => {
                        rebuild_queued = true;
                    }
                }
            }

            if rebuild_queued {
                rebuild_queued = false;
                rebuild_wasm_app(&rebuild_plan, &mut watch_clients);
            } else {
                for (file_name, content) in pending_live_changes.drain(..) {
                    broadcast_hot_reload_event(
                        WasmHotReloadEvent {
                            kind: "live_change".to_string(),
                            file_name,
                            content,
                        },
                        &mut watch_clients,
                    );
                }
            }

            let message = match rx_request.recv_timeout(Duration::from_millis(100)) {
                Ok(message) => message,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };

            match message {
                HttpServerRequest::ConnectWebSocket {
                    web_socket_id,
                    headers,
                    response_sender,
                } => {
                    if headers.path == "/$watch" {
                        watch_clients.insert(web_socket_id, response_sender);
                    }
                }
                HttpServerRequest::DisconnectWebSocket { web_socket_id } => {
                    watch_clients.remove(&web_socket_id);
                }
                HttpServerRequest::BinaryMessage { .. } => {}
                HttpServerRequest::TextMessage { .. } => {}
                HttpServerRequest::Get {
                    headers,
                    response_sender,
                } => {
                    let mut path = headers.path.as_str();
                    let query = headers.search.as_deref().unwrap_or("");
                    if path == "/" {
                        path = "/index.html";
                    }
                    let cache_control = "no-store, must-revalidate";
                    let cache_extra = "Pragma: no-cache\r\n\
                        Expires: 0\r\n\
                        ";

                    // alright wasm http server
                    if path == "/$watch" || path == "/favicon.ico" {
                        let header = "HTTP/1.1 200 OK\r\n\
                        Cache-Control: max-age:0\r\n\
                        Connection: close\r\n\r\n"
                            .to_string();
                        let _ = response_sender.send(HttpServerResponse::new(header, vec![]));
                        continue;
                    }
                    if path == "/$report_error" {
                        let encoded = query.strip_prefix("data=").unwrap_or(query);
                        let decoded = decode_query_component(encoded);
                        println!("Browser error report: {}", decoded);
                        let header = "HTTP/1.1 200 OK\r\n\
                        Cache-Control: max-age:0\r\n\
                        Connection: close\r\n\r\n"
                            .to_string();
                        let _ = response_sender.send(HttpServerResponse::new(header, vec![]));
                        continue;
                    }

                    if path.contains("..") || path.contains('\\') {
                        let body = b"Bad request".to_vec();
                        let header = format!(
                            "HTTP/1.1 400 Bad Request\r\n\
                            Content-Type: text/plain\r\n\
                            Content-Length: {}\r\n\
                            Connection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = response_sender.send(HttpServerResponse::new(header, body));
                        continue;
                    }

                    let is_spa_route = |request_path: &str| {
                        if request_path.starts_with("/$") || request_path == "/favicon.ico" {
                            return false;
                        }
                        let trimmed = request_path.trim_end_matches('/');
                        let last_segment = trimmed.rsplit('/').next().unwrap_or("");
                        !last_segment.is_empty() && !last_segment.contains('.')
                    };

                    let mut spa_fallback_to_index = false;
                    let mime_type = if path.ends_with(".html") {
                        "text/html"
                    } else if path.ends_with(".wasm") {
                        "application/wasm"
                    } else if path.ends_with(".css") {
                        "text/css"
                    } else if path.ends_with(".js") {
                        "text/javascript"
                    } else if path.ends_with(".ttf") {
                        "application/ttf"
                    } else if path.ends_with(".ttf.2") {
                        "application/ttf"
                    } else if path.ends_with(".otf") {
                        "font/otf"
                    } else if path.ends_with(".otf.2") {
                        "font/otf"
                    } else if path.ends_with(".png") {
                        "image/png"
                    } else if path.ends_with(".jpg") {
                        "image/jpg"
                    } else if path.ends_with(".svg") {
                        "image/svg+xml"
                    } else if path.ends_with(".glb") {
                        "model/gltf-binary"
                    } else if path.ends_with(".bin") {
                        "application/octet-stream"
                    } else if path.ends_with(".md") {
                        "text/markdown"
                    } else if path.ends_with(".woff") {
                        "font/woff"
                    } else if path.ends_with(".woff2") {
                        "font/woff2"
                    } else if is_spa_route(path) {
                        spa_fallback_to_index = true;
                        path = "/index.html";
                        "text/html"
                    } else {
                        println!("Wasm webserver 404 (unknown mime/path): {}", headers.path);
                        let body = b"Not found".to_vec();
                        let header = format!(
                            "HTTP/1.1 404 Not Found\r\n\
                            Content-Type: text/plain\r\n\
                            Content-Length: {}\r\n\
                            Connection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = response_sender.send(HttpServerResponse::new(header, body));
                        continue;
                    };

                    if spa_fallback_to_index {
                        println!("Wasm webserver SPA fallback: {} -> {}", headers.path, path);
                    }
                    let path = path.strip_prefix("/").unwrap();

                    let path = root.join(&path);
                    let compressed_path = path.parent().and_then(|parent| {
                        path.file_name()
                            .map(|name| parent.join(format!("{}.br", name.to_string_lossy())))
                    });
                    let wants_brotli = client_accepts_brotli(headers.accept_encoding.as_deref());
                    //println!("OPENING {:?}", path);
                    if wants_brotli {
                        if let Some(compressed_path) = compressed_path.as_ref() {
                            if let Ok(mut file_handle) = File::open(compressed_path) {
                                let mut body = Vec::<u8>::new();
                                if file_handle.read_to_end(&mut body).is_ok() {
                                    let coop_coep_headers = if threaded {
                                        "Cross-Origin-Embedder-Policy: require-corp\r\n\
                                        Cross-Origin-Opener-Policy: same-origin\r\n"
                                    } else {
                                        ""
                                    };
                                    let header = format!(
                                        "HTTP/1.1 200 OK\r\n\
                                        Content-Type: {}\r\n\
                                        {}\
                                        Vary: Accept-Encoding\r\n\
                                        Content-Encoding: br\r\n\
                                        Cache-Control: {}\r\n\
                                        {}\
                                        Content-Length: {}\r\n\
                                        Connection: close\r\n\r\n",
                                        mime_type,
                                        coop_coep_headers,
                                        cache_control,
                                        cache_extra,
                                        body.len()
                                    );
                                    let _ =
                                        response_sender.send(HttpServerResponse::new(header, body));
                                    continue;
                                }
                            }
                        }
                    }
                    if let Ok(mut file_handle) = File::open(&path) {
                        let mut body = Vec::<u8>::new();
                        if file_handle.read_to_end(&mut body).is_ok() {
                            let coop_coep_headers = if threaded {
                                "Cross-Origin-Embedder-Policy: require-corp\r\n\
                                Cross-Origin-Opener-Policy: same-origin\r\n"
                            } else {
                                ""
                            };
                            let vary_header =
                                if compressed_path.as_ref().is_some_and(|path| path.exists()) {
                                    "Vary: Accept-Encoding\r\n"
                                } else {
                                    ""
                                };
                            let header = format!(
                                "HTTP/1.1 200 OK\r\n\
                                Content-Type: {}\r\n\
                                {}\
                                {}\
                                Cache-Control: {}\r\n\
                                {}\
                                Content-Length: {}\r\n\
                                Connection: close\r\n\r\n",
                                mime_type,
                                coop_coep_headers,
                                vary_header,
                                cache_control,
                                cache_extra,
                                body.len()
                            );
                            let _ = response_sender.send(HttpServerResponse::new(header, body));
                        }
                    } else {
                        println!("Wasm webserver 404 (missing file): {}", headers.path);
                        let body = b"Not found".to_vec();
                        let header = format!(
                            "HTTP/1.1 404 Not Found\r\n\
                            Content-Type: text/plain\r\n\
                            Content-Length: {}\r\n\
                            Connection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = response_sender.send(HttpServerResponse::new(header, body));
                    }
                }
                HttpServerRequest::Post {
                    headers,
                    body,
                    response,
                } => {
                    let path = headers
                        .path
                        .split('?')
                        .next()
                        .unwrap_or(headers.path.as_str());
                    if path == "/$report_error" {
                        let message = String::from_utf8_lossy(&body);
                        println!("Browser error report: {}", message);
                        let header = "HTTP/1.1 200 OK\r\n\
                            Cache-Control: max-age:0\r\n\
                            Connection: close\r\n\r\n"
                            .to_string();
                        let _ = response.send(HttpServerResponse::new(header, vec![]));
                    } else {
                        let body = b"Not found".to_vec();
                        let header = format!(
                            "HTTP/1.1 404 Not Found\r\n\
                            Content-Type: text/plain\r\n\
                            Content-Length: {}\r\n\
                            Connection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = response.send(HttpServerResponse::new(header, body));
                    }
                }
                HttpServerRequest::PostPending { body, .. } => {
                    body.reject(HttpServerResponse::new(
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
                        Vec::new(),
                    ));
                }
            }
        }
    });
    loop_thread
        .join()
        .map_err(|_| "wasm webserver event loop thread panicked".to_string())?;
    Ok(())
}

fn client_accepts_brotli(header: Option<&str>) -> bool {
    let Some(header) = header else {
        return false;
    };
    for encoding in header.split(',') {
        let mut parts = encoding.trim().split(';');
        let name = parts.next().unwrap_or("").trim();
        if !name.eq_ignore_ascii_case("br") {
            continue;
        }
        let mut allowed = true;
        for part in parts {
            let part = part.trim();
            if let Some(q) = part.strip_prefix("q=") {
                allowed = q.parse::<f32>().map(|value| value > 0.0).unwrap_or(true);
            }
        }
        if allowed {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_wasm_config() -> WasmConfig {
        WasmConfig {
            compiler: Compiler::Rustc,
            compare_compilers: false,
            strip: false,
            lan: false,
            port: None,
            brotli: false,
            bindgen: false,
            threads: true,
            optimize_size: false,
            wasm_opt: false,
            production: false,
            lto: None,
            opt_level: "z",
            panic_trap: None,
            no_location_detail: false,
            size_report: false,
            keep_names: false,
            split: false,
            split_auto: false,
            split_functions: false,
            split_functions_threshold: 200,
            hot_reload: false,
            link_table: false,
            opt_speed: None,
            pack: None,
            web_backend: makepad_web_pack::pack::WebBackend::Auto,
        }
    }

    #[test]
    fn generated_html_asks_for_the_web_backend_before_the_runtime_starts() {
        use makepad_web_pack::pack::WebBackend;
        let auto = generate_html("demo", None, None, false, None, &test_wasm_config());
        assert!(!auto.contains("makepadWebBackend"));
        for backend in [WebBackend::WebGl2, WebBackend::WebGpu] {
            let config = WasmConfig { web_backend: backend, ..test_wasm_config() };
            let html = generate_html("demo", None, None, false, None, &config);
            let asked = html.find(&backend.page_script()).unwrap_or_else(|| panic!("{}", backend.name()));
            assert!(asked < html.find("await import('./makepad_platform/web.js')").unwrap());
        }
    }

    #[test]
    fn generated_html_keeps_early_hooks_and_delegates_to_crash_reporter() {
        let html = generate_html("demo", None, None, false, None, &test_wasm_config());
        assert!(!html.contains("host_bridge"));
        assert!(html.contains("new WasmWebGL (wasm, this, canvas)"));
        assert!(html.contains("window.addEventListener('error'"));
        assert!(html.contains("window.addEventListener('unhandledrejection'"));
        assert!(html.contains("window.makepad_report_browser_issue = reportBrowserIssue"));
        assert!(html.contains("window.makepad_crash_reporter"));
        assert!(html.contains("await import('./makepad_platform/web.js')"));
        assert!(html.contains("makepad_crash_reporter.set_wasm(wasm)"));
        assert!(html.contains("/$report_error?data="));
    }

    #[test]
    fn generated_html_connects_the_app_bridge_with_split_loading() {
        let path = "./demo.host.0123456789abcdef.js";
        let html = generate_html("demo", Some("./data.bin"), Some("./secondary.wasm"), true,
            Some(path), &test_wasm_config());
        assert!(html.contains(&format!("rel='modulepreload' href='{path}'")));
        assert!(html.contains(&format!("const createHostBridge = (await import('{path}')).default")));
        assert!(html.contains("new WasmWebGL (wasm, this, canvas, { host_bridge: createHostBridge() })"));
        assert!(html.contains("split_data_url: './data.bin', secondary_wasm_url: './secondary.wasm', defer_secondary_wasm: true"));
    }

    #[test]
    fn script_mod_extraction_ignores_non_code_segments() {
        let source = r###"
            // script_mod!{ ignored_comment }
            const STR: &str = "script_mod!{ ignored_string }";
            const RAW: &str = r#"script_mod!{ ignored_raw }"#;

            script_mod!{
                use mod.prelude.widgets.*
                ui: Root{}
            }
        "###;

        let bodies = extract_script_mod_bodies_from_rust_file(source).unwrap();
        assert_eq!(bodies.len(), 1);
        assert!(bodies[0].contains("ui: Root{}"));
        assert!(!bodies[0].contains("ignored_comment"));
        assert!(!bodies[0].contains("ignored_string"));
        assert!(!bodies[0].contains("ignored_raw"));
    }

    #[test]
    fn script_mod_extraction_stays_stable_for_outside_edits() {
        let before = r#"
            fn helper() -> usize { 1 }
            script_mod!{
                use mod.prelude.widgets.*
                ui: Root{}
            }
        "#;
        let after = r#"
            fn helper() -> usize { 2 }
            script_mod!{
                use mod.prelude.widgets.*
                ui: Root{}
            }
        "#;

        assert_eq!(
            extract_script_mod_bodies_from_rust_file(before).unwrap(),
            extract_script_mod_bodies_from_rust_file(after).unwrap()
        );
    }

    #[test]
    fn wasm_rebuild_filter_skips_temp_and_target_paths() {
        assert!(should_trigger_wasm_rebuild(Path::new(
            "/tmp/app/src/main.rs"
        )));
        assert!(should_trigger_wasm_rebuild(Path::new(
            "/tmp/app/resources/theme.ron"
        )));
        assert!(!should_trigger_wasm_rebuild(Path::new(
            "/tmp/app/target/debug/main.rs"
        )));
        assert!(!should_trigger_wasm_rebuild(Path::new(
            "/tmp/app/src/main.rs.swp"
        )));
        assert!(!should_trigger_wasm_rebuild(Path::new(
            "/tmp/app/.git/index"
        )));
    }

    #[test]
    fn brotli_negotiation_respects_accept_encoding() {
        assert!(client_accepts_brotli(Some("gzip, br")));
        assert!(client_accepts_brotli(Some("br;q=1.0, gzip;q=0.8")));
        assert!(!client_accepts_brotli(Some("gzip, br;q=0")));
        assert!(!client_accepts_brotli(Some("gzip, deflate")));
        assert!(!client_accepts_brotli(None));
    }

    #[test]
    fn parses_binaryen_version_output() {
        assert_eq!(
            parse_binaryen_version("wasm-opt version 123 (git deadbeef)"),
            Some(123)
        );
        assert_eq!(parse_binaryen_version("unexpected output"), None);
    }

    #[test]
    fn package_artifacts_are_the_hashed_or_legacy_outputs_only() {
        for name in [
            "app.wasm",
            "app.wasm.br",
            "app.0123456789abcdef.wasm",
            "app.0123456789abcdef.wasm.br",
            "app.secondary.wasm",
            "app.secondary.fedcba9876543210.wasm.br",
            "app.data.bin",
            "app.data.0123456789abcdef.bin.br",
            "app.host.0123456789abcdef.js",
            "app.host.0123456789abcdef.js.br",
        ] {
            assert!(is_package_artifact("app", name), "{name}");
        }
        for name in [
            "app.names.wasm",
            "application.wasm",
            "app.0123.wasm",
            "app.0123456789abcdeg.wasm",
            "app.data.wasm",
            "app.secondary.bin",
            "app.host.js",
            "app.other.0123456789abcdef.js",
            "index.html",
            "app.wasm.br.old",
        ] {
            assert!(!is_package_artifact("app", name), "{name}");
        }
    }

    #[test]
    fn content_hash_is_stable_and_content_sensitive() {
        assert_eq!(content_hash_hex(b""), "cbf29ce484222325");
        assert_eq!(content_hash_hex(b"a"), "af63dc4c8601ec8c");
        assert_ne!(content_hash_hex(b"ab"), content_hash_hex(b"ba"));
        assert_eq!(content_hash_hex(b"makepad").len(), 16);
    }
}
