#![forbid(unsafe_code)]

//! Finds the tests of a WPT checkout and reads their metadata.
//!
//! Besides CSS script tests and crashtests, we discover pages that link a reference
//! (`<link rel=match>` or `rel=mismatch`) or load `check-layout-th.js` or `testharness.js`.
//! References (in `reference/` folders, named `*-ref.*` / `*-notref.*`, or
//! linked by a test) and support files are not tests, except for the shared pages of
//! `css/reference/` that link a reference of their own. Metadata comes from a
//! scan of the `<link>`, `<meta>` and `<script>` tags, not a full parse.
use crate::{RefRelation, ReftestLink, WptCase, WptTestKind};
use makepad_web_paint::{parse_fuzzy_meta, FuzzyRule, FuzzySpec};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// The test metadata of one page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageMetadata {
    /// `(relation, href)` of every reference link, in order.
    pub links: Vec<(RefRelation, String)>,
    pub fuzzy: Vec<FuzzyRule>,
    /// Query or fragment suffixes in declaration order, including the empty variant.
    pub variants: Vec<String>,
    /// `<meta name=flags>` tokens.
    pub flags: Vec<String>,
    /// `<meta name=timeout content=long>`.
    pub long: bool,
    /// `<meta name=reftest-pages>`: the pages a print reftest compares, as first and last
    /// page numbers. Empty for all of them.
    pub pages: Vec<(usize, usize)>,
    /// External scripts, including SVG `href` and `xlink:href`.
    pub scripts: Vec<String>,
    /// Any `<script>` at all, inline or not.
    pub has_script: bool,
}

impl PageMetadata {
    pub fn kind(&self) -> Option<WptTestKind> {
        let loads = |name: &str| self.scripts.iter().any(|s| s.rsplit('/').next() == Some(name));
        if !self.links.is_empty() {
            Some(WptTestKind::Reftest)
        } else if loads("check-layout-th.js") {
            Some(WptTestKind::CheckLayout)
        } else if loads("testharness.js") {
            Some(WptTestKind::Testharness)
        } else {
            None
        }
    }

    /// The fuzzy rule for the reference `href`: one naming it, else one for all.
    pub fn fuzzy_for(&self, href: &str) -> FuzzySpec {
        let named = self.fuzzy.iter().find(|r| r.ref_href.as_deref().is_some_and(|h| href == h || href.ends_with(&format!("/{h}"))));
        named.or_else(|| self.fuzzy.iter().find(|r| r.ref_href.is_none())).map_or(FuzzySpec::EXACT, |r| r.spec)
    }
}

/// The attributes of the tag that starts at `html[at..]` (after `<name`).
fn attributes(tag: &str) -> Vec<(String, String)> {
    let b = tag.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        let start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' && b[i] != b'/' {
            i += 1;
        }
        if start == i {
            break;
        }
        let name = tag[start..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                let s = i + 1;
                i = s;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                value = tag[s..i.min(b.len())].to_owned();
                i += 1;
            } else {
                let s = i;
                while i < b.len() && !b[i].is_ascii_whitespace() {
                    i += 1;
                }
                value = tag[s..i].to_owned();
            }
        }
        out.push((name, value.replace("&amp;", "&")));
    }
    out
}

/// A page number, or a range of them that may be open at either end: `2`, `4-6`, `-3`, `9-`.
fn page_range(text: &str) -> Option<(usize, usize)> {
    let text = text.trim();
    let Some((first, last)) = text.split_once('-') else { return text.parse().ok().map(|page| (page, page)) };
    let end = |text: &str, open: usize| if text.trim().is_empty() { Some(open) } else { text.trim().parse().ok() };
    Some((end(first, 1)?, end(last, usize::MAX)?))
}

/// Whether the test at `rel` is compared as it prints: its name ends in `-print`, before any
/// flags, or it is in a directory of print tests.
pub fn is_print(rel: &str) -> bool {
    let name = crate::runner::page_name(rel);
    let dirs = rel.split(['?', '#']).next().unwrap_or(rel).strip_suffix(name).unwrap_or_default();
    name.split('.').next().is_some_and(|stem| stem.ends_with("-print")) || dirs.split('/').any(|dir| dir == "print")
}

/// Reads the test metadata out of a page's source.
pub fn parse_metadata(html: &str) -> PageMetadata {
    metadata(html, false)
}

pub(crate) fn metadata(html: &str, svg: bool) -> PageMetadata {
    let mut m = PageMetadata::default();
    let lower = html.to_ascii_lowercase();
    let mut at = 0;
    while let Some(off) = lower[at..].find('<') {
        let start = at + off + 1;
        if lower[start..].starts_with("!--") {
            // A comment hides its markup: `<!-- <link rel=match ...> -->` is no reference.
            at = lower[start + 3..].find("-->").map_or(lower.len(), |e| start + 3 + e + 3);
            continue;
        }
        let end = lower[start..].find('>').map_or(lower.len(), |e| start + e);
        let tag = &html[start..end];
        let name_end = tag.find(|c: char| c.is_ascii_whitespace() || c == '/').unwrap_or(tag.len());
        let name = tag[..name_end].to_ascii_lowercase();
        let attrs = || attributes(&tag[name_end..]);
        let get = |a: &[(String, String)], k: &str| a.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let local = if svg { name.rsplit(':').next().unwrap_or(&name) } else { &name };
        match local {
            "link" => {
                let a = attrs();
                let rel = get(&a, "rel").unwrap_or_default().to_ascii_lowercase();
                let relation = match rel.trim() {
                    "match" => Some(RefRelation::Match),
                    "mismatch" => Some(RefRelation::Mismatch),
                    _ => None,
                };
                if let (Some(r), Some(href)) = (relation, get(&a, "href")) {
                    m.links.push((r, href));
                }
            }
            "meta" => {
                let a = attrs();
                let content = get(&a, "content").unwrap_or_default();
                match get(&a, "name").unwrap_or_default().to_ascii_lowercase().as_str() {
                    "variant" if a.iter().any(|(k, _)| k == "content") && (content.is_empty() || content.starts_with(['?', '#'])) => m.variants.push(content),
                    "fuzzy" => m.fuzzy.extend(parse_fuzzy_meta(&content)),
                    "reftest-pages" => m.pages.extend(content.split(',').filter_map(page_range)),
                    "timeout" => m.long = content.trim() == "long",
                    "flags" => m.flags.extend(content.split_ascii_whitespace().map(str::to_owned)),
                    _ => {}
                }
            }
            "script" => {
                m.has_script = true;
                let a = attrs();
                let mut src = get(&a, "src");
                if svg {
                    src = src.or_else(|| get(&a, "href")).or_else(|| get(&a, "xlink:href"));
                }
                m.scripts.extend(src);
                // XML can close a script in its start tag.
                if !svg || !tag.trim_end().ends_with('/') {
                    let body = &lower[end..];
                    let close = if svg { body.find(&format!("</{name}")) } else { body.find("</script") };
                    at = close.map_or(lower.len(), |e| end + e + 1);
                    continue;
                }
            }
            "iframe" if !m.has_script => {
                let a = attrs();
                m.has_script = ["onload", "src", "srcdoc"].iter().any(|key| get(&a, key).is_some());
            }
            "body" | "svg" | "img" => {
                if !m.has_script && get(&attrs(), "onload").is_some() {
                    m.has_script = true;
                }
            }
            _ => {}
        }
        at = end.min(lower.len());
    }
    m
}

/// `css/CSS2/box/x.html` → `CSS2/box`; `css/css-flexbox/a/b.html` → `css-flexbox`.
pub fn module_key(rel_path: &str) -> String {
    let path = rel_path.strip_prefix("css/").or_else(|| rel_path.strip_prefix("corpus/")).unwrap_or(rel_path);
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        ["CSS2", sub, _, ..] => format!("CSS2/{sub}"),
        [first, _, ..] => (*first).to_owned(),
        _ => "root".to_owned(),
    }
}

/// Resolves `href` against the page at `base` (both under the served root),
/// preserving any `?query` string while stripping `#fragment`.
pub(crate) fn resolve_href(base: &str, href: &str) -> String {
    let href = href.trim();
    if href.eq_ignore_ascii_case("about:blank") {
        return "about:blank".to_owned();
    }
    let href = href.split('#').next().unwrap_or("").trim();
    let (path_part, query) = match href.split_once('?') {
        Some((p, q)) => (p.trim(), Some(q)),
        None => (href, None),
    };
    let resolved = if let Some(abs) = path_part.strip_prefix('/') {
        normalize(abs.split('/').collect())
    } else {
        let base_path = base.split(['?', '#']).next().unwrap_or(base);
        let mut parts: Vec<&str> = base_path.split('/').collect();
        parts.pop();
        parts.extend(path_part.split('/'));
        normalize(parts)
    };
    match query {
        Some(q) => format!("{resolved}?{q}"),
        None => resolved,
    }
}

fn normalize(parts: Vec<&str>) -> String {
    let mut out: Vec<&str> = Vec::new();
    for p in parts {
        match p {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            p => out.push(p),
        }
    }
    out.join("/")
}

/// `MAKEPAD_WPT_ROOT`, when set to a folder.
pub fn wpt_root_from_env() -> Option<PathBuf> {
    std::env::var_os("MAKEPAD_WPT_ROOT").map(PathBuf::from).filter(|p| p.is_dir())
}

const SKIP_DIRS: &[&str] = &["support", "reference", "resources", "tools", "fonts", "META"];

/// The references that every CSS module shares. Some are tests too, as in WPT's manifest: they
/// link a reference of their own, which proves that what they show can be told from plain text.
const SHARED_REFERENCES: &str = "css/reference";

fn is_shared_reference(rel: &str) -> bool {
    rel.strip_prefix(SHARED_REFERENCES).is_some_and(|rest| rest.starts_with('/'))
}

fn is_css(path: &str) -> bool {
    path == "css" || path.starts_with("css/")
}

fn is_page(name: &str) -> bool {
    [".html", ".htm", ".xht", ".xhtml", ".xml"].iter().any(|e| name.ends_with(e))
}

fn is_reference_name(name: &str) -> bool {
    let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
    stem.ends_with("-ref") || stem.ends_with("-notref") || stem.starts_with("ref-") || name.contains("-manual.")
}

fn walk(dir: &Path, rel: &str, out: &mut Vec<(String, PathBuf)>) -> std::io::Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = e.path();
        let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
        let kind = e.file_type()?;
        if kind.is_dir() {
            let skipped = SKIP_DIRS.contains(&name.as_str()) && child != SHARED_REFERENCES;
            if !name.starts_with('.') && !skipped && (name != "crashtests" || is_css(rel)) {
                walk(&path, &child, out)?;
            }
        } else if kind.is_file() && !is_reference_name(&name) && (is_page(&name)
            || is_css(rel) && (name.ends_with(".svg") || crate::script_tests::is_source(&name))) {
            out.push((child, path));
        }
    }
    Ok(())
}

/// The case for the page at `rel` (under the served root), if it is a test.
pub fn case_for(rel: &str, meta: &PageMetadata) -> Option<WptCase> {
    let name = crate::runner::page_name(rel);
    // A descriptive "-crash-" in the middle of a name can belong to
    // an ordinary harness or print reftest. Keep its explicit assertions.
    let kind = if is_css(rel) && (rel.split('/').any(|p| p == "crashtests") || name.contains("-crash.")) {
        WptTestKind::Crashtest
    } else if let Some(kind) = meta.kind() {
        kind
    } else if is_css(rel) && name.contains("-crash-") {
        WptTestKind::Crashtest
    } else {
        return None;
    };
    let refs = meta.links.iter().map(|(relation, href)| ReftestLink {
        relation: *relation,
        ref_path: resolve_href(rel, href),
        fuzzy: meta.fuzzy_for(href),
    }).collect();
    let skip_reason = meta.flags.iter().find(|f| matches!(f.as_str(), "interact" | "animated" | "userstyle"))
        .map(|f| format!("flags: {f}"));
    let id = rel.strip_prefix("css/").or_else(|| rel.strip_prefix("corpus/")).unwrap_or(rel);
    let id = if is_css(rel) && name.ends_with(".svg") {
        id.to_owned()
    } else {
        id.rsplit_once('.').map_or(id, |(s, _)| s).to_owned()
    };
    Some(WptCase { id, module: module_key(rel), rel_path: rel.to_owned(), kind, refs, variants: meta.variants.clone(), has_script: meta.has_script, skip_reason })
}

/// The tests under `wpt_root/subdir` (default `css`), sorted by path.
/// Pages that no test kind recognizes, and pages other tests use as
/// references (outside `css/reference/`), are left out; interactive or animated flags are kept
/// as skips. XHTML pages run: the transport serves them as HTML.
pub fn discover_wpt_dir(wpt_root: &Path, subdir: Option<&str>) -> std::io::Result<Vec<WptCase>> {
    let subdir = subdir.unwrap_or("css").trim_matches('/');
    let mut files = Vec::new();
    walk(&wpt_root.join(subdir), subdir, &mut files)?;
    let mut pages = Vec::new();
    let mut referenced = HashSet::new();
    for (rel, path) in files {
        let html = String::from_utf8_lossy(&std::fs::read(&path)?).into_owned();
        if is_css(&rel) && crate::script_tests::is_source(&rel) {
            pages.extend(crate::script_tests::pages(&rel, &html));
            continue;
        }
        let meta = metadata(&html, rel.ends_with(".svg"));
        for (_, href) in &meta.links {
            let resolved = resolve_href(&rel, href);
            referenced.insert(resolved.split('?').next().unwrap_or(&resolved).to_owned());
        }
        pages.push((rel, meta));
    }
    let mut cases = Vec::new();
    for (rel, meta) in pages {
        if referenced.contains(&rel) && !is_shared_reference(&rel) { continue }
        let Some(mut case) = case_for(&rel, &meta) else { continue };
        if !is_css(&rel) || case.variants.is_empty() {
            cases.push(case);
            continue;
        }
        // Select, time and report each CSS URL independently, including an explicit bare URL.
        for suffix in std::mem::take(&mut case.variants) {
            let mut variant = case.clone();
            variant.id.push_str(&suffix);
            variant.rel_path.push_str(&suffix);
            cases.push(variant);
        }
    }
    Ok(cases)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_and_paths() {
        let m = parse_metadata(
            "<link rel=match href='a-ref.html'><LINK REL=\"mismatch\" href=b.html><meta name=fuzzy content=\"a-ref.html:0-2;0-10\">\
             <meta name=flags content='ahem interact'><meta name=timeout content=long><meta name=reftest-pages content='-2, 4,6-7,9-'><script>if (a<b) {}</script><script src=/resources/testharness.js></script>",
        );
        assert!(parse_metadata("<iframe src=child.html>").has_script);
        assert!(parse_metadata("<iframe srcdoc=hello>").has_script);
        assert_eq!(m.links, vec![(RefRelation::Match, "a-ref.html".into()), (RefRelation::Mismatch, "b.html".into())]);
        assert_eq!(m.fuzzy_for("a-ref.html").total_pixels.max, 10);
        assert_eq!(m.fuzzy_for("b.html"), FuzzySpec::EXACT);
        assert_eq!((m.flags, m.long), (vec!["ahem".to_owned(), "interact".to_owned()], true));
        assert_eq!(m.pages, vec![(1, 2), (4, 4), (6, 7), (9, usize::MAX)]);
        assert!(is_print("css/a/b-print.html") && is_print("css/a/b-print.tentative.html?c") && is_print("css/a/print/b.html"));
        assert!(!is_print("css/a/b-print-ref.html") && !is_print("css/printing/b.html"));
        assert_eq!(m.scripts, vec!["/resources/testharness.js"]);
        assert_eq!(resolve_href("css/a/b/t.html", "../ref/r.html#x"), "css/a/ref/r.html");
        assert_eq!(resolve_href("css/a/b/t.html", "../ref/r.html?rotate#x"), "css/a/ref/r.html?rotate");
        assert_eq!(resolve_href("css/a/t.html", "/css/r.html"), "css/r.html");
        assert_eq!(module_key("css/CSS2/floats/f.xht"), "CSS2/floats");
        assert_eq!(module_key("css/css-grid/alignment/x.html"), "css-grid");
    }
}
