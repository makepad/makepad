use crate::font_assets::FontAssetManifest;
use crate::makepad_wasm_strip::{
    opt::ir::{self, ExternKind, ImportDesc, Module},
    wasm_size_profile, ProfileOptions,
};
use std::{collections::HashMap, fs, path::{Path, PathBuf}};

const WASM_HEADER: &[u8; 8] = b"\0asm\x01\0\0\0";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WasmSectionSizes {
    pub raw_bytes: usize,
    pub code_bytes: usize,
    pub data_bytes: usize,
    pub custom_bytes: usize,
    pub name_bytes: usize,
}

impl WasmSectionSizes {
    pub fn has_name_section(&self) -> bool {
        self.name_bytes != 0
    }
}

#[derive(Clone, Debug)]
struct Section<'a> {
    id: u8,
    encoded: &'a [u8],
    #[cfg_attr(not(test), allow(dead_code))]
    payload: &'a [u8],
    custom_name: Option<&'a str>,
}

fn read_var_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32, String> {
    let mut value = 0u32;
    for shift in (0..=28).step_by(7) {
        let byte = *bytes
            .get(*cursor)
            .ok_or_else(|| "truncated unsigned LEB128".to_string())?;
        *cursor += 1;
        if shift == 28 && byte & 0xf0 != 0 {
            return Err("overflowing unsigned LEB128".to_string());
        }
        value |= u32::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err("overflowing unsigned LEB128".to_string())
}

fn parse_sections(bytes: &[u8]) -> Result<Vec<Section<'_>>, String> {
    if bytes.get(..WASM_HEADER.len()) != Some(WASM_HEADER.as_slice()) {
        return Err("invalid wasm header".to_string());
    }

    let mut sections = Vec::new();
    let mut cursor = WASM_HEADER.len();
    while cursor < bytes.len() {
        let start = cursor;
        let id = bytes[cursor];
        cursor += 1;
        let payload_len = read_var_u32(bytes, &mut cursor)? as usize;
        let payload_start = cursor;
        let end = payload_start
            .checked_add(payload_len)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| "truncated wasm section".to_string())?;
        let payload = &bytes[payload_start..end];
        let custom_name = if id == 0 {
            let mut name_cursor = 0;
            let name_len = read_var_u32(payload, &mut name_cursor)? as usize;
            let name_end = name_cursor
                .checked_add(name_len)
                .filter(|name_end| *name_end <= payload.len())
                .ok_or_else(|| "truncated wasm custom section name".to_string())?;
            Some(
                std::str::from_utf8(&payload[name_cursor..name_end])
                    .map_err(|_| "non-UTF-8 wasm custom section name".to_string())?,
            )
        } else {
            None
        };
        sections.push(Section {
            id,
            encoded: &bytes[start..end],
            payload,
            custom_name,
        });
        cursor = end;
    }
    Ok(sections)
}

pub fn wasm_section_sizes(bytes: &[u8]) -> Result<WasmSectionSizes, String> {
    let sections = parse_sections(bytes)?;
    let mut sizes = WasmSectionSizes {
        raw_bytes: bytes.len(),
        ..WasmSectionSizes::default()
    };
    for section in sections {
        match section.id {
            0 => {
                sizes.custom_bytes += section.encoded.len();
                if section.custom_name == Some("name") {
                    sizes.name_bytes += section.encoded.len();
                }
            }
            10 => sizes.code_bytes += section.encoded.len(),
            11 => sizes.data_bytes += section.encoded.len(),
            _ => {}
        }
    }
    Ok(sizes)
}

fn artifact_size(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|metadata| metadata.len())
}

fn brotli_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".br");
    PathBuf::from(name)
}

fn display_size(size: Option<u64>) -> String {
    size.map(|size| size.to_string())
        .unwrap_or_else(|| "-".to_string())
}

pub fn print_package_size_report(
    app: &str,
    config_id: &str,
    wasm_path: &Path,
    split_data_path: Option<&str>,
    secondary_wasm_path: Option<&str>,
) -> Result<(), String> {
    let wasm = fs::read(wasm_path)
        .map_err(|err| format!("Cannot read wasm size-report input {:?}: {err}", wasm_path))?;
    let sizes = wasm_section_sizes(&wasm)
        .map_err(|err| format!("Cannot parse wasm size-report input {:?}: {err}", wasm_path))?;
    let wasm_brotli = artifact_size(&brotli_path(wasm_path));
    let parent = wasm_path
        .parent()
        .ok_or_else(|| format!("Wasm size-report input has no parent: {:?}", wasm_path))?;
    let data_path = split_data_path.map(|path| parent.join(path));
    let secondary_path = secondary_wasm_path.map(|path| parent.join(path));
    let data_bytes = data_path.as_deref().and_then(artifact_size);
    let secondary_bytes = secondary_path.as_deref().and_then(artifact_size);

    let compressed_parts = [
        wasm_brotli,
        data_path.as_deref().and_then(|path| artifact_size(&brotli_path(path))),
        secondary_path.as_deref().and_then(|path| artifact_size(&brotli_path(path))),
    ];
    let compressed_total = if compressed_parts.iter().any(Option::is_some) {
        Some(compressed_parts.into_iter().flatten().sum::<u64>())
    } else {
        None
    };
    let custom_name = format!(
        "{}/{}",
        sizes.custom_bytes,
        if sizes.has_name_section() { "yes" } else { "no" }
    );

    println!("Wasm verification size report (exact bytes):");
    println!("| App | Git/config ID | Raw WASM | Brotli WASM | Code | Data | Custom/name | Primary | .data.bin | Secondary | Compressed total |");
    println!("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    println!(
        "| {app} | {config_id} | {} | {} | {} | {} | {custom_name} | {} | {} | {} | {} |",
        sizes.raw_bytes,
        display_size(wasm_brotli),
        sizes.code_bytes,
        sizes.data_bytes,
        sizes.raw_bytes,
        display_size(data_bytes),
        display_size(secondary_bytes),
        display_size(compressed_total),
    );
    Ok(())
}

// A secondary module imports the primary's definitions via $p. Match
// their names and signatures, including the grown table and memory limits.
fn split_exports(module: &Module) -> HashMap<&str, ImportDesc> {
    let funcs = module.func_type_indices();
    let tables = module.table_types();
    let memories = module.memory_types();
    let globals = module.global_types();
    module.exports.iter().map(|export| {
        let i = export.index as usize;
        let desc = match export.kind {
            ExternKind::Func => ImportDesc::Func(funcs[i]),
            ExternKind::Table => ImportDesc::Table(tables[i]),
            ExternKind::Memory => ImportDesc::Memory(memories[i]),
            ExternKind::Global => ImportDesc::Global(globals[i]),
        };
        (export.name.as_str(), desc)
    }).collect()
}

fn validate_module(bytes: &[u8], primary: Option<&Module>) -> Result<Module, String> {
    let module = ir::decode(bytes)?;
    ir::validate_module(&module)?;
    let exports = primary.map(split_exports).unwrap_or_default();
    let mut unresolved = Vec::new();
    for import in &module.imports {
        let resolved = match (import.module.as_str(), primary) {
            ("env", _) => import.name.starts_with("js_") && matches!(import.desc, ImportDesc::Func(_)),
            ("$p", Some(primary)) => match (exports.get(import.name.as_str()), &import.desc) {
                (Some(ImportDesc::Func(a)), ImportDesc::Func(b)) => {
                    primary.types[*a as usize] == module.types[*b as usize]
                }
                (Some(desc), expected) => desc == expected,
                _ => false,
            },
            _ => false,
        };
        if !resolved {
            unresolved.push(format!("{}.{}", import.module, import.name));
        }
    }
    if !unresolved.is_empty() {
        return Err(format!("unresolved Wasm imports: {}", unresolved.join(", ")));
    }
    if primary.is_some() && !matches!(exports.get("$s"), Some(ImportDesc::Table(_))) {
        return Err("primary Wasm is missing the split table export $s".to_string());
    }
    Ok(module)
}

fn compressed_bytes(path: &Path) -> Result<u64, String> {
    let br = brotli_path(path);
    fs::metadata(&br).map(|meta| meta.len())
        .map_err(|err| format!("Cannot measure {}: {err}", br.display()))
}

#[derive(Clone, Debug, Default)]
pub struct CompilerSizes {
    linked: WasmSectionSizes,
    primary: u64,
    wasm_br: u64,
    secondary_br: u64,
    data_br: u64,
    js_br: u64,
    fonts_br: u64,
    html_css_br: u64,
    defer_secondary: bool,
    profile: String,
}

impl CompilerSizes {
    /// Measure the files referenced by this build, including the hashed
    /// split URLs. A missing .br sibling is a packaging error.
    pub fn read(
        linked_wasm: &Path,
        wasm_dest: &Path,
        split_data_path: Option<&str>,
        secondary_wasm_path: Option<&str>,
        defer_secondary: bool,
        runtime_js: &[(PathBuf, PathBuf)],
        fonts: &FontAssetManifest,
    ) -> Result<Self, String> {
        let parent = wasm_dest.parent().ok_or_else(|| format!("Missing parent for {wasm_dest:?}"))?;
        let read = |path: &Path| fs::read(path).map_err(|e| format!("Cannot read {path:?}: {e}"));
        let linked = read(linked_wasm)?;
        validate_module(&linked, None).map_err(|e| format!("{linked_wasm:?}: {e}"))?;
        let profile = wasm_size_profile(&linked, &ProfileOptions::default())
            .map_err(|_| format!("Cannot profile {linked_wasm:?}"))?.to_text(10);
        let shipped = read(wasm_dest)?;
        let primary = validate_module(&shipped, None).map_err(|e| format!("{wasm_dest:?}: {e}"))?;
        let secondary_br = if let Some(url) = secondary_wasm_path {
            let path = parent.join(url);
            validate_module(&read(&path)?, Some(&primary)).map_err(|e| format!("{path:?}: {e}"))?;
            compressed_bytes(&path)?
        } else {
            0
        };
        let data_br = split_data_path.map(|url| compressed_bytes(&parent.join(url)))
            .transpose()?.unwrap_or_default();
        let js_br = runtime_js.iter().map(|(_, dest)| compressed_bytes(dest)).sum::<Result<_, _>>()?;
        let fonts_br = fonts.assets().map(|url| compressed_bytes(&parent.join(url))).sum::<Result<_, _>>()?;
        let html_css_br = compressed_bytes(&parent.join("index.html"))?
            + compressed_bytes(&parent.join("makepad_platform/full_canvas.css"))?;
        Ok(Self {
            linked: wasm_section_sizes(&linked)?,
            primary: shipped.len() as u64,
            wasm_br: compressed_bytes(wasm_dest)?,
            secondary_br,
            data_br,
            js_br,
            fonts_br,
            html_css_br,
            defer_secondary,
            profile,
        })
    }

    fn total(&self) -> u64 {
        self.wasm_br + self.data_br + self.secondary_br + self.js_br + self.fonts_br + self.html_css_br
    }

    fn first_load(&self) -> u64 {
        self.total() - if self.defer_secondary { self.secondary_br } else { 0 }
    }
}

fn delta(before: u64, after: u64) -> String {
    if before == 0 {
        return if after == 0 { "0.00%".into() } else { "—".into() };
    }
    format!("{:+.2}%", (after as f64 - before as f64) * 100.0 / before as f64)
}

pub fn print_compiler_comparison_table(
    rustc: &CompilerSizes,
    relax: &CompilerSizes,
    rustc_label: &str,
    relax_label: &str,
) {
    println!("\nWasm comparison in bytes. Both builds validated with makepad-wasm-strip.");
    println!("Only env.js_* functions are external. Split imports resolve against the primary.\n");
    println!("| Metric | {rustc_label} | {relax_label} | Delta |");
    println!("|---|---:|---:|---:|");
    let row = |label: &str, value: fn(&CompilerSizes) -> u64| {
        let (a, b) = (value(rustc), value(relax));
        println!("| {label} | {a} | {b} | {} |", delta(a, b));
    };
    row("Raw WASM (linked)", |s| s.linked.raw_bytes as u64);
    row("Code", |s| s.linked.code_bytes as u64);
    row("Data", |s| s.linked.data_bytes as u64);
    row("Custom", |s| s.linked.custom_bytes as u64);
    row("Name (included in custom)", |s| s.linked.name_bytes as u64);
    row("Primary WASM (packaged)", |s| s.primary);
    row("Primary .wasm.br (Brotli q11)", |s| s.wasm_br);
    row("Secondary .wasm.br", |s| s.secondary_br);
    row("Split .data.bin.br", |s| s.data_br);
    row("Runtime JS .br", |s| s.js_br);
    row("Fonts .br", |s| s.fonts_br);
    row("HTML + CSS .br", |s| s.html_css_br);
    row("Total first-load .br", CompilerSizes::first_load);
    row("Total including deferred .br", CompilerSizes::total);
    println!("\nFirst load counts the runtime modules, declared fonts, page, style and startup Wasm.");
    println!("A deferred secondary is fetched concurrently and counted only in the last row.");
    println!("\n{relax_label} before stripping and splitting\n{}", relax.profile);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::makepad_wasm_strip::wasm_strip_custom_sections;

    fn section(id: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() < 128);
        let mut out = vec![id, payload.len() as u8];
        out.extend_from_slice(payload);
        out
    }

    fn fixture() -> Vec<u8> {
        let mut wasm = WASM_HEADER.to_vec();
        wasm.extend(section(1, &[1, 0x60, 0, 0]));
        wasm.extend(section(3, &[1, 0]));
        wasm.extend(section(5, &[1, 0, 1]));
        wasm.extend(section(10, &[1, 2, 0, 0x0b]));
        wasm.extend(section(0, &[4, b'n', b'a', b'm', b'e']));
        wasm.extend(section(11, &[1, 0, 0x41, 0, 0x0b, 1, 7]));
        wasm.extend(section(0, &[1, b'x', 1]));
        wasm
    }

    #[test]
    fn parses_fixture_section_sizes_and_name_presence() {
        let wasm = fixture();
        assert_eq!(
            wasm_section_sizes(&wasm).unwrap(),
            WasmSectionSizes {
                raw_bytes: wasm.len(),
                code_bytes: 6,
                data_bytes: 9,
                custom_bytes: 12,
                name_bytes: 7,
            }
        );
    }

    #[test]
    fn custom_strip_removes_name_and_preserves_code_and_data_payloads() {
        let before = fixture();
        let after = wasm_strip_custom_sections(&before).unwrap();
        let before_sections = parse_sections(&before).unwrap();
        let after_sections = parse_sections(&after).unwrap();

        assert!(wasm_section_sizes(&before).unwrap().has_name_section());
        assert!(!wasm_section_sizes(&after).unwrap().has_name_section());
        for id in [10, 11] {
            let before_payloads = before_sections
                .iter()
                .filter(|section| section.id == id)
                .map(|section| section.payload)
                .collect::<Vec<_>>();
            let after_payloads = after_sections
                .iter()
                .filter(|section| section.id == id)
                .map(|section| section.payload)
                .collect::<Vec<_>>();
            assert_eq!(before_payloads, after_payloads);
        }
    }

    #[test]
    fn rejects_truncated_sections() {
        let mut wasm = WASM_HEADER.to_vec();
        wasm.extend([10, 4, 1]);
        assert!(wasm_section_sizes(&wasm).is_err());
    }

    #[test]
    fn first_load_includes_data_and_only_awaited_secondary() {
        let mut sizes = CompilerSizes {
            wasm_br: 50,
            secondary_br: 31,
            data_br: 12,
            js_br: 4,
            fonts_br: 2,
            html_css_br: 1,
            ..CompilerSizes::default()
        };
        assert_eq!(sizes.first_load(), 100);
        sizes.defer_secondary = true;
        assert_eq!(sizes.first_load(), 69);
        assert_eq!(sizes.total(), 100);
        assert_eq!(delta(80, 84), "+5.00%");
        assert_eq!(delta(80, 70), "-12.50%");
        assert_eq!(delta(0, 7), "—");
        assert_eq!(delta(0, 0), "0.00%");
    }

    #[test]
    fn validation_checks_bodies_and_host_imports() {
        let mut wasm = WASM_HEADER.to_vec();
        wasm.extend(section(1, &[1, 0x60, 0, 0]));
        wasm.extend(section(2, b"\x01\x03env\x04js_a\0\0"));
        validate_module(&wasm, None).unwrap();
        let mut invalid = wasm.clone();
        invalid.extend(section(3, &[1, 0]));
        invalid.extend(section(10, &[1, 3, 0, 0x1a, 0x0b]));
        assert!(validate_module(&invalid, None).is_err());
        let env = wasm.windows(3).position(|name| name == b"env").unwrap();
        wasm[env] = b'x';
        assert!(validate_module(&wasm, None).unwrap_err().contains("xnv.js_a"));
    }

    #[test]
    fn split_imports_must_link_to_matching_primary_exports() {
        let mut wasm = WASM_HEADER.to_vec();
        wasm.extend(section(1, &[1, 0x60, 0, 0]));
        wasm.extend(section(3, &[1, 0]));
        wasm.extend(section(4, &[1, 0x70, 0, 1]));
        wasm.extend(section(5, &[1, 0, 1]));
        wasm.extend(section(7, b"\x01\x01f\0\0"));
        wasm.extend(section(10, &[1, 2, 0, 0x0b]));
        let split = crate::makepad_wasm_strip::wasm_split_functions(&wasm, 0).unwrap();
        let mut primary = validate_module(&split.primary_wasm, None).unwrap();
        validate_module(&split.secondary_wasm, Some(&primary)).unwrap();
        assert!(validate_module(&split.secondary_wasm, None).is_err());
        primary.exports.retain(|export| export.name != "$m0");
        let error = validate_module(&split.secondary_wasm, Some(&primary)).unwrap_err();
        assert!(error.contains("$p.$m0"), "{error}");
    }
}
