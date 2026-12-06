//! Test262 metadata: the YAML frontmatter of a test file, the directory
//! walk over an official Test262 checkout, and the scoreboard categories.

use super::{Test262Case, Test262Flag, Test262Metadata, Test262Negative};
use crate::EvalPhase;
use std::path::{Path, PathBuf};

/// Features outside ECMA-262 proper (Intl, host agents, Stage 3 proposals)
/// that a run skips unless asked to include every feature. A feature
/// matches an entry equal to it or starting with it and a non-alphanumeric
/// character (`Intl` covers `Intl.Locale` and `Intl-enumeration`).
pub const UNSUPPORTED_NON_CORE_FEATURES: &[&str] = &[
    "Intl",
    "Temporal",
    "ShadowRealm",
    "Atomics",
    "SharedArrayBuffer",
    "decorators",
    "source-phase-imports",
    "import-defer",
    "json-modules",
    "tail-call-optimization",
    "IsHTMLDDA",
    "cross-realm",
];

/// Directories of a checkout that are not ECMA-262 conformance tests.
const NON_CORE_DIRS: &[&str] = &["intl402/", "staging/"];

/// The first unsupported feature `features` names, if any.
pub fn unsupported_feature(features: &[String]) -> Option<&str> {
    features.iter().map(|f| f.as_str()).find(|f| {
        UNSUPPORTED_NON_CORE_FEATURES.iter().any(|e| {
            f.strip_prefix(e).is_some_and(|rest| rest.chars().next().is_none_or(|c| !c.is_ascii_alphanumeric()))
        })
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    None,
    Description,
    Flags,
    Includes,
    Features,
    Negative,
    /// A key this runner does not use (`info`, `author`, ...).
    Other,
}

fn unquote(s: &str) -> &str {
    let s = s.trim();
    for q in ['"', '\''] {
        if let Some(inner) = s.strip_prefix(q).and_then(|r| r.strip_suffix(q)) {
            return inner;
        }
    }
    s
}

fn parse_flag(s: &str) -> Option<Test262Flag> {
    Some(match s {
        "onlyStrict" => Test262Flag::OnlyStrict,
        "noStrict" => Test262Flag::NoStrict,
        "module" => Test262Flag::Module,
        "raw" => Test262Flag::Raw,
        "async" => Test262Flag::Async,
        "CanBlockIsFalse" => Test262Flag::CanBlockIsFalse,
        "CanBlockIsTrue" => Test262Flag::CanBlockIsTrue,
        "generated" => Test262Flag::Generated,
        "non-deterministic" => Test262Flag::NonDeterministic,
        _ => return None,
    })
}

fn parse_phase(s: &str) -> Option<EvalPhase> {
    match s {
        // `early` is the ES5-era name of the parse phase.
        "parse" | "early" => Some(EvalPhase::Parse),
        "resolution" => Some(EvalPhase::Resolution),
        "runtime" => Some(EvalPhase::Runtime),
        _ => None,
    }
}

fn push_item(meta: &mut Test262Metadata, key: Key, item: &str) {
    let item = unquote(item);
    if item.is_empty() {
        return;
    }
    match key {
        Key::Flags => {
            if let Some(f) = parse_flag(item) {
                if !meta.flags.contains(&f) {
                    meta.flags.push(f);
                }
            }
        }
        Key::Includes => meta.includes.push(item.to_string()),
        Key::Features => meta.features.push(item.to_string()),
        _ => {}
    }
}

/// Parses the `/*--- ... ---*/` YAML block of a Test262 file. A file
/// without one yields default metadata.
pub fn parse_frontmatter(source: &str) -> Test262Metadata {
    let mut meta = Test262Metadata::default();
    let Some(start) = source.find("/*---") else { return meta };
    let body = &source[start + 5..];
    let Some(end) = body.find("---*/") else { return meta };
    let mut key = Key::None;
    // Inside a `|` or `>` block scalar: lines indented past column 0 belong to it.
    let mut block_scalar = false;
    let (mut es5id, mut es6id) = (None, None);
    let (mut neg_phase, mut neg_type) = (None, None);
    for line in body[..end].lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            if block_scalar && key == Key::Description && !meta.description.is_empty() {
                meta.description.push('\n');
            }
            continue;
        }
        let indented = line.starts_with([' ', '\t']);
        if indented {
            if block_scalar {
                if key == Key::Description {
                    if !meta.description.is_empty() && !meta.description.ends_with('\n') {
                        meta.description.push(' ');
                    }
                    meta.description.push_str(trimmed);
                }
                continue;
            }
            if let Some(item) = trimmed.strip_prefix('-') {
                push_item(&mut meta, key, item);
            } else if key == Key::Negative {
                if let Some((k, v)) = trimmed.split_once(':') {
                    match k.trim() {
                        "phase" => neg_phase = parse_phase(unquote(v)),
                        "type" => neg_type = Some(unquote(v).to_string()),
                        _ => {}
                    }
                }
            }
            continue;
        }
        block_scalar = false;
        let Some((k, v)) = trimmed.split_once(':') else { continue };
        let v = v.trim();
        key = match k.trim() {
            "description" => Key::Description,
            "flags" => Key::Flags,
            "includes" => Key::Includes,
            "features" => Key::Features,
            "negative" => Key::Negative,
            "esid" => {
                meta.esid = Some(unquote(v).to_string());
                Key::Other
            }
            "es5id" => {
                es5id = Some(unquote(v).to_string());
                Key::Other
            }
            "es6id" => {
                es6id = Some(unquote(v).to_string());
                Key::Other
            }
            _ => Key::Other,
        };
        if matches!(v, "|" | ">" | "|-" | ">-" | "|+" | ">+") {
            block_scalar = true;
            continue;
        }
        match key {
            Key::Description => meta.description = unquote(v).to_string(),
            Key::Flags | Key::Includes | Key::Features => {
                if let Some(list) = v.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
                    for item in list.split(',') {
                        push_item(&mut meta, key, item);
                    }
                }
            }
            _ => {}
        }
    }
    meta.description = meta.description.trim().to_string();
    if meta.esid.is_none() {
        meta.esid = es6id.or(es5id);
    }
    if let (Some(phase), Some(error_type)) = (neg_phase, neg_type) {
        meta.negative = Some(Test262Negative { phase, error_type });
    }
    meta
}

/// `MAKEPAD_TEST262_ROOT`, when set and non-empty: the root of an official
/// Test262 checkout (the folder holding `test/` and `harness/`).
pub fn test262_root_from_env() -> Option<PathBuf> {
    std::env::var_os("MAKEPAD_TEST262_ROOT").filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The scoreboard category of a test path relative to `<root>/test`: its
/// first two folders (`language/expressions`, `built-ins/Math`,
/// `annexB/built-ins`), or its only folder.
pub fn category_for_path(rel_path: &str) -> String {
    let rel = rel_path.trim_start_matches("./").trim_start_matches("test/");
    let dirs: Vec<&str> = rel.split('/').collect();
    match dirs.len() {
        0 | 1 => "(root)".to_string(),
        2 => dirs[0].to_string(),
        _ => format!("{}/{}", dirs[0], dirs[1]),
    }
}

/// Every test file under `<root>/test[/subdir]` in a deterministic order:
/// `.js` files other than module fixtures (`*_FIXTURE.js`). Cases naming
/// an unsupported feature, needing a blocking agent, or living in a
/// non-core folder get a `skip_reason` when `skip_unsupported_features`.
pub fn discover_test262_dir(root: &Path, subdir: Option<&str>, skip_unsupported_features: bool) -> std::io::Result<Vec<Test262Case>> {
    let test_root = root.join("test");
    let mut start = test_root.clone();
    if let Some(sub) = subdir.filter(|s| !s.is_empty()) {
        start = start.join(sub.trim_matches('/'));
    }
    let mut files = Vec::new();
    walk(&start, &mut files)?;
    let mut cases = Vec::with_capacity(files.len());
    for path in files {
        let rel = path.strip_prefix(&test_root).unwrap_or(&path);
        let id = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
        let source = std::fs::read_to_string(&path)?;
        let meta = parse_frontmatter(&source);
        let mut skip_reason = None;
        if skip_unsupported_features {
            if let Some(dir) = NON_CORE_DIRS.iter().find(|d| id.starts_with(**d)) {
                skip_reason = Some(format!("non-core folder {dir}"));
            } else if let Some(f) = unsupported_feature(&meta.features) {
                skip_reason = Some(format!("unsupported feature {f}"));
            } else if meta.has_flag(Test262Flag::CanBlockIsTrue) {
                skip_reason = Some("needs an agent that can block".to_string());
            }
        }
        cases.push(Test262Case { category: category_for_path(&id), id, source, meta, disk_path: Some(path), skip_reason });
    }
    Ok(cases)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    if dir.is_file() {
        out.push(dir.to_path_buf());
        return Ok(());
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)?.map(|e| e.map(|e| e.path())).collect::<Result<_, _>>()?;
    entries.sort();
    for path in entries {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if path.is_dir() {
            walk(&path, out)?;
        } else if name.ends_with(".js") && !name.ends_with("_FIXTURE.js") {
            out.push(path);
        }
    }
    Ok(())
}
