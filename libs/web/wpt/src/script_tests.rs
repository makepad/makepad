#![forbid(unsafe_code)]

//! CSS script tests have one HTML URL per supported global. A dedicated worker
//! needs its own entry point so dependencies execute in that worker's realm.
use crate::{json_str, PageMetadata, WptFsTransport};

pub(crate) fn is_source(path: &str) -> bool {
    path.ends_with(".any.js") || path.ends_with(".window.js")
}

fn directives(source: &str) -> impl Iterator<Item = (&str, &str)> {
    source.trim_start_matches('\u{feff}').lines().map(str::trim)
        .take_while(|line| line.is_empty() || line.starts_with("//"))
        .filter_map(|line| {
            let (k, v) = line.strip_prefix("//")?.trim().strip_prefix("META:")?.split_once('=')?;
            Some((k.trim(), v.trim()))
        })
}

pub(crate) fn pages(path: &str, source: &str) -> Vec<(String, PageMetadata)> {
    let mut globals = "";
    let mut meta = PageMetadata { has_script: true, scripts: vec!["/resources/testharness.js".into()], ..Default::default() };
    for (key, value) in directives(source) {
        match key {
            "global" => globals = value,
            "variant" if value.is_empty() || value.starts_with(['?', '#']) => meta.variants.push(value.into()),
            _ => {}
        }
    }
    let names: Vec<_> = globals.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    let defaults = names.iter().all(|n| n.starts_with('!'));
    let window = (defaults || names.contains(&"window")) && !names.contains(&"!window");
    let worker = (defaults || names.contains(&"worker") || names.contains(&"dedicatedworker"))
        && !names.contains(&"!worker") && !names.contains(&"!dedicatedworker");
    let stem = path.strip_suffix(".js").unwrap();
    let mut pages = Vec::new();
    if path.ends_with(".window.js") || window {
        pages.push((format!("{stem}.html"), meta.clone()));
    }
    if path.ends_with(".any.js") && worker {
        pages.push((format!("{stem}.worker.html"), meta));
    }
    pages
}

/// Generate only the requested resource. Reading the original through the same
/// transport keeps virtual files, checkout confinement and MIME handling intact.
pub(crate) fn resource(fs: &WptFsTransport, path: &str) -> Option<(Vec<u8>, &'static str)> {
    if !path.starts_with("css/") { return None }
    let worker = path.ends_with(".any.worker.html") || path.ends_with(".any.worker.js");
    let stem = if worker {
        path.strip_suffix(".worker.html").or_else(|| path.strip_suffix(".worker.js"))?
    } else {
        path.strip_suffix(".html").filter(|p| p.ends_with(".any") || p.ends_with(".window"))?
    };
    let (bytes, _) = fs.resolve(&format!("{stem}.js"))?;
    let source = String::from_utf8_lossy(&bytes);
    let name = stem.rsplit('/').next()?;
    let mut title = name;
    let mut scripts = Vec::new();
    let mut long = false;
    for (key, value) in directives(&source) {
        match key {
            "title" => title = value,
            "script" => scripts.push(value),
            "timeout" => long = value == "long",
            _ => {}
        }
    }
    let global = format!("self.GLOBAL = {{ isWindow: () => {}, isWorker: () => {worker}, isShadowRealm: () => false }};", !worker);
    let test = format!("{name}.js");
    scripts.push(&test);
    if path.ends_with(".js") {
        let mut js = format!("{global}\nself.META_TITLE = {};\nimportScripts('/resources/testharness.js');\n", json_str(title));
        for script in scripts {
            js.push_str(&format!("importScripts({});\n", json_str(script)));
        }
        js.push_str("done();\n");
        return Some((js.into_bytes(), "text/javascript"));
    }
    let esc = |s: &str| s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;");
    let mut html = format!("<!doctype html><meta charset=utf-8><title>{}</title>", esc(title));
    if long { html.push_str("<meta name=timeout content=long>"); }
    if !worker { html.push_str(&format!("<script>{global}</script>")); }
    html.push_str("<script src=/resources/testharness.js></script><script src=/resources/testharnessreport.js></script><div id=log></div>");
    if worker {
        let entry = json_str(&format!("{name}.worker.js")).replace('<', "\\u003c");
        html.push_str(&format!("<script>const worker = new Worker({entry} + location.search + location.hash);"));
        html.push_str(r#"
if (typeof fetch_tests_from_worker === "function") {
    fetch_tests_from_worker(worker);
} else {
    worker.onmessage = e => {
        if (e.data && e.data.__wptReport) console.log("__WPT_REPORT__:" + JSON.stringify(e.data.__wptReport));
    };
}
</script>"#);
    } else {
        for script in scripts {
            html.push_str(&format!("<script src=\"{}\"></script>", esc(script)));
        }
    }
    Some((html.into_bytes(), "text/html; charset=utf-8"))
}
