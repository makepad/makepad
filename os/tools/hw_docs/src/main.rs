#![forbid(unsafe_code)]

mod catalog;
mod check;
mod ingest;
mod parser;
mod report;

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::Path;

const USAGE: &str = "Usage: hw-docs {check|stats|render-matrix} DOCS_ROOT
       hw-docs render-matrix DOCS_ROOT [--boards|--mmio-detail]
       hw-docs diff-catalog OLD_CATALOG NEW_CATALOG
       hw-docs ingest-dtsi EXTRACT MMIO_TOML";

fn library(command: &str, root: &Path) -> Result<String, String> {
    let apple = root.join("apple");
    let catalog = catalog::load(&apple.join("catalog"))?;
    if command == "render-matrix" {
        return Ok(report::matrix(&catalog));
    }
    let documents = check::documents(root)?;
    catalog::references(&catalog, &apple)?;
    if command == "check" {
        return Ok("Hardware library check passed.\n".into());
    }
    let mut counts = BTreeMap::new();
    let record_confidences = catalog.values().flat_map(|rows| {
        rows.values()
            .filter_map(|row| row.fields.get("confidence")?.string())
    });
    for level in documents
        .levels
        .iter()
        .map(String::as_str)
        .chain(record_confidences)
    {
        *counts.entry(level).or_insert(0usize) += 1;
    }

    let mut out = format!("docs: {}\n", documents.levels.len());
    for schema in catalog::SCHEMAS {
        let label = if schema.file == "mmio_map" {
            "MMIO entries"
        } else {
            schema.file
        };
        writeln!(out, "{label}: {}", catalog[schema.file].len()).unwrap();
    }
    out.push_str("Confidence (documents and tagged catalog records)\n");
    for level in catalog::LEVELS {
        writeln!(out, "  {level}: {}", counts.get(level).unwrap_or(&0)).unwrap();
    }
    out.push_str("Inline Markdown tags (occurrences, including guides)\n");
    for (level, count) in catalog::LEVELS.iter().zip(documents.inline_tags) {
        writeln!(out, "  {level}: {count}").unwrap();
    }
    Ok(out)
}

fn run(args: &[String]) -> Result<String, String> {
    match args {
        [cmd, root] if matches!(cmd.as_str(), "stats" | "check" | "render-matrix") => {
            library(cmd, Path::new(root))
        }
        [cmd, root, section] if cmd == "render-matrix" => {
            let catalog = catalog::load(&Path::new(root).join("apple/catalog"))?;
            match section.as_str() {
                "--boards" => Ok(report::boards(&catalog)),
                "--mmio-detail" => Ok(report::address_map(&catalog)),
                _ => Err("Unknown matrix section. Use --boards or --mmio-detail.".into()),
            }
        }
        [cmd, old, new] if cmd == "diff-catalog" => {
            let old = catalog::load(Path::new(old))?;
            let new = catalog::load(Path::new(new))?;
            Ok(report::diff(&old, &new))
        }
        [cmd, extract, map] if cmd == "ingest-dtsi" => {
            ingest::ingest(Path::new(extract), Path::new(map))
        }
        _ => Err(USAGE.into()),
    }
}

fn main() {
    match run(&std::env::args().skip(1).collect::<Vec<_>>()) {
        Ok(out) => print!("{out}"),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}
