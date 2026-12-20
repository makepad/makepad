//! Font files by their logical resource path (`makepad_widgets/resources/IBMPlexSans-Text.ttf`,
//! as `font_policy` and `crate_resource` name them), for text drawn away from the text layout:
//! model text materials, vector canvases and CAD lettering. A file is read once per process
//! from where the app keeps it, never compiled into the binary. makepad-draw hands over every
//! font file it loads (a web page's package, a packaged app) with [`provide`]; a native source
//! checkout also maps the widgets' own file in place.

use crate::font_face::FontData;
use std::collections::BTreeMap;
use std::sync::Mutex;

static FILES: Mutex<BTreeMap<String, FontData>> = Mutex::new(BTreeMap::new());

/// Supplies the bytes of the font file at `path` for every later [`read`] of it.
pub fn provide(path: &str, data: FontData) {
    FILES.lock().unwrap().insert(path.to_string(), data);
}

/// The font file at `path`: as provided, else read from the source checkout.
pub fn read(path: &str) -> Result<FontData, String> {
    if let Some(data) = FILES.lock().unwrap().get(path) {
        return Ok(data.clone());
    }
    let data = read_from_checkout(path)
        .map_err(|e| format!("font file '{path}' is not provided (font_files::provide): {e}"))?;
    Ok(FILES.lock().unwrap().entry(path.to_string()).or_insert(data).clone())
}

/// The widgets' own file where the build's source checkout is at hand (`makepad run`, tests).
#[cfg(not(target_arch = "wasm32"))]
fn read_from_checkout(path: &str) -> Result<FontData, String> {
    let file = path.strip_prefix("makepad_widgets/").ok_or("not a widgets font")?;
    let widgets = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../widgets");
    FontData::from_file_mmap_or_read(widgets.join(file)).map_err(|e| e.to_string())
}

#[cfg(target_arch = "wasm32")]
fn read_from_checkout(_path: &str) -> Result<FontData, String> {
    Err("a web build reads no source checkout".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn reads_a_widgets_font_once_and_prefers_what_a_host_provides() {
        let path = "makepad_widgets/resources/LiberationMono-Regular.ttf";
        let first = read(path).unwrap();
        assert!(first.as_slice().starts_with(&[0, 1, 0, 0]), "a TrueType file");
        assert!(read(path).unwrap().ptr_eq(&first), "read once per process");
        provide("app/resources/Font.ttf", FontData::from_vec(first.as_slice().to_vec()));
        assert_eq!(read("app/resources/Font.ttf").unwrap().as_slice(), first.as_slice());
        let missing = read("app/resources/Missing.ttf").unwrap_err();
        assert!(missing.contains("Missing.ttf") && missing.contains("provide"), "{missing}");
    }

    /// The crates that draw text away from the layout read their faces here: none compiles a
    /// font file into its binary (`include_bytes!` in a test module or test file is fine).
    #[test]
    fn no_runtime_text_crate_bakes_a_font_file() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut baked = Vec::new();
        for dir in ["libs/model/src", "libs/csg", "draw/src"] {
            for file in rust_files(&root.join(dir)) {
                let relative = file.strip_prefix(&root).unwrap();
                let name = file.file_name().unwrap().to_string_lossy().into_owned();
                let is_test_file = name == "tests.rs" || name.ends_with("_tests.rs") || name.starts_with("tests_")
                    || relative.components().any(|c| matches!(c.as_os_str().to_str(), Some("tests" | "benches" | "examples")));
                if is_test_file {
                    continue;
                }
                let source = std::fs::read_to_string(&file).unwrap();
                for (line, text) in production_lines(&source) {
                    let lower = text.to_ascii_lowercase();
                    if lower.contains("include_bytes!(") && [".ttf\"", ".otf\"", ".ttc\""].iter().any(|ext| lower.contains(ext)) {
                        baked.push(format!("{}:{}", relative.display(), line + 1));
                    }
                }
            }
        }
        assert!(baked.is_empty(), "font files compiled in (read them with font_files::read): {baked:?}");
        assert!(production_lines("const A: u8 = 1;\n#[cfg(all(target_arch = \"wasm32\", test))]\nmod tests {\n    x\n}\nconst B: u8 = 2;\n")
            .map(|(_, l)| l).eq(["const A: u8 = 1;", "const B: u8 = 2;"]));
    }

    fn rust_files(dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if path.file_name().is_some_and(|n| n != "target") {
                    files.extend(rust_files(&path));
                }
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
        files
    }

    /// The lines outside the file's top-level test modules: from a `#[cfg(..test..)]` attribute
    /// on `mod name {` through the `}` that closes it in the first column.
    fn production_lines(source: &str) -> impl Iterator<Item = (usize, &str)> {
        let lines: Vec<&str> = source.lines().collect();
        let mut keep = vec![true; lines.len()];
        let mut i = 0;
        while i < lines.len() {
            let attr = lines[i].trim_start();
            let opens_test_mod = attr.starts_with("#[cfg(") && attr.contains("test")
                && lines[i + 1..].iter().find(|l| !l.trim_start().starts_with("#[")).is_some_and(|l| {
                    let l = l.trim_start_matches("pub(crate) ").trim_start_matches("pub ");
                    l.starts_with("mod ") && l.trim_end().ends_with('{')
                });
            if opens_test_mod {
                while i < lines.len() && !lines[i].starts_with('}') {
                    keep[i] = false;
                    i += 1;
                }
                if i < lines.len() {
                    keep[i] = false;
                }
            }
            i += 1;
        }
        lines.into_iter().enumerate().filter(move |(i, _)| keep[*i])
    }
}
