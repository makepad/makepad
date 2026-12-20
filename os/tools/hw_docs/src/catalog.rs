use crate::parser::{self, Row, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path};

pub const LEVELS: [&str; 5] = [
    "UNKNOWN",
    "PROVISIONAL",
    "COMMUNITY-RE",
    "DT-VERIFIED",
    "VERIFIED-HW",
];

pub struct Schema {
    pub file: &'static str,
    pub section: &'static str,
    // Prefixes: string, nonnegative integer, boolean, string list, integer list.
    // A '?' allows an explicitly unknown scalar.
    fields: &'static str,
}

pub const SCHEMAS: [Schema; 5] = [
    Schema {
        file: "chips",
        section: "chip",
        fields: concat!(
            "s:id s:name s:family s:tier s:soc n:year n?:dies n:p_cores n:e_cores ",
            "s:p_core_arch s:e_core_arch n?:p_max_mhz n?:e_max_mhz s:gpu_gen ",
            "s:gpu_isa N:gpu_cores n?:ane_cores n?:aic_version s:dart_gen ",
            "s:boot_model b?:has_sme b?:has_mte s:confidence s:last_verified"
        ),
    },
    Schema {
        file: "gpus",
        section: "gpu",
        fields: concat!(
            "s:id s:family s:variant s:isa s:path S:firmware_abis b?:ray_tracing ",
            "b?:mesh_shading b?:cooperative_matrix b?:neural_accelerators s:notes ",
            "s:confidence s:last_verified"
        ),
    },
    Schema {
        file: "boards",
        section: "board",
        fields: concat!(
            "s:id s:name s:soc s:chip s:group s:apple_model n:year s:display_panel ",
            "s:display_res n?:refresh_max_hz b?:promotion b?:hdr b:notch ",
            "n?:external_displays_max s:wireless s:touch_id S:adt_versions ",
            "s:confidence s:last_verified"
        ),
    },
    Schema {
        file: "mmio_map",
        section: "mmio",
        fields: concat!(
            "s:soc s:source_dtsi s:subsystem s:node s:base S:compatibles ",
            "s:confidence s:notes"
        ),
    },
    Schema {
        file: "features",
        section: "feature",
        fields: concat!(
            "s:id s:name b:applies_to_all S:boards s:makepados_status s:driver_crate ",
            "s:spec_doc"
        ),
    },
];

pub type Rows = BTreeMap<String, Row>;
pub type Catalog = BTreeMap<&'static str, Rows>;

pub fn hex(s: &str) -> Result<u64, String> {
    let digits = s.strip_prefix("0x").unwrap_or("");
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid hex base {s:?}"));
    }
    u64::from_str_radix(digits, 16).map_err(|_| format!("hex base outside u64: {s}"))
}

pub fn date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10
        || b[4] != b'-'
        || b[7] != b'-'
        || b.iter()
            .enumerate()
            .any(|(i, c)| i != 4 && i != 7 && !c.is_ascii_digit())
    {
        return false;
    }
    let y = s[..4].parse::<u32>().unwrap();
    let m = s[5..7].parse::<u32>().unwrap();
    let d = s[8..].parse::<u32>().unwrap();
    let max = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        2 => 28,
        _ => 0,
    };
    y > 0 && d > 0 && d <= max
}

pub fn identity(row: &Row) -> String {
    if row.section == "mmio" {
        format!(
            "{}/{}#{}",
            row.s("source_dtsi"),
            row.s("node"),
            row.fields
                .get("occurrence")
                .map(Value::display)
                .unwrap_or_else(|| "1".into())
        )
    } else {
        row.s("id").into()
    }
}

fn validate(schema: &Schema, r: &Row) -> Result<(), String> {
    if r.section != schema.section {
        return Err(format!("expected [[{}]]", schema.section));
    }
    for spec in schema.fields.split_whitespace() {
        let (kind, key) = spec.split_once(':').unwrap();
        let value = r.fields.get(key).ok_or_else(|| format!("missing {key}"))?;
        if kind.ends_with('?') && value.string() == Some("unknown") {
            continue;
        }
        let valid = match kind.as_bytes()[0] {
            b's' => value.string().is_some_and(|s| !s.trim().is_empty()),
            b'n' => matches!(value,Value::Int(n) if *n>=0),
            b'b' => matches!(value, Value::Bool(_)),
            b'S' => {
                matches!(value,Value::Array(a) if a.iter().all(|v|v.string().is_some_and(|s|!s.is_empty())))
            }
            b'N' => {
                matches!(value,Value::Array(a) if a.iter().all(|v|matches!(v,Value::Int(n) if *n>0)))
            }
            _ => unreachable!(),
        };
        if !valid {
            return Err(format!("invalid {key} ({value})"));
        }
    }
    if r.fields.contains_key("confidence") && !LEVELS.contains(&r.s("confidence")) {
        return Err("invalid confidence".into());
    }
    if r.fields.contains_key("last_verified") && !date(r.s("last_verified")) {
        return Err("invalid last_verified".into());
    }
    match schema.section {
        "mmio" => {
            hex(r.s("base"))?;
            if crate::ingest::soc(r.s("source_dtsi")).as_deref() != Some(r.s("soc")) {
                return Err("soc disagrees with source_dtsi".into());
            }
            if r.fields
                .get("occurrence")
                .is_some_and(|v| !matches!(v,Value::Int(n) if *n>=1))
            {
                return Err("invalid occurrence".into());
            }
        }
        "feature" => {
            if !["planned", "in-progress", "implemented", "blocked-re"]
                .contains(&r.s("makepados_status"))
            {
                return Err("invalid makepados_status".into());
            }
            if let Value::Array(boards) = &r.fields["boards"] {
                if boards.is_empty() != (r.fields["applies_to_all"] == Value::Bool(true)) {
                    return Err("inconsistent feature board scope".into());
                }
            }
        }
        "chip" => {
            if !["1", "2", "3", "unknown"].contains(&r.cell("aic_version").as_str())
                || !["t8020", "t6000", "t8110", "unknown"].contains(&r.s("dart_gen"))
                || !["m1n1-el2", "aura-sptm-gl2", "unknown"].contains(&r.s("boot_model"))
            {
                return Err("invalid chip controller or boot model".into());
            }
        }
        _ => (),
    }
    Ok(())
}

pub fn read_rows(path: &Path, schema: &Schema) -> Result<Rows, String> {
    let input = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut rows = Rows::new();
    for row in parser::parse(&input).map_err(|e| format!("{}: {e}", path.display()))? {
        let location = format!("{}:{} ({})", path.display(), row.line, identity(&row));
        validate(schema, &row).map_err(|e| format!("{location}: {e}"))?;
        if rows.insert(identity(&row), row).is_some() {
            return Err(format!("{location}: duplicate record"));
        }
    }
    Ok(rows)
}

pub fn load(dir: &Path) -> Result<Catalog, String> {
    SCHEMAS
        .iter()
        .map(|s| Ok((s.file, read_rows(&dir.join(format!("{}.toml", s.file)), s)?)))
        .collect()
}

pub fn references(c: &Catalog, apple: &Path) -> Result<(), String> {
    for (name, rows) in c {
        if rows.is_empty() {
            return Err(format!("{name}: empty catalog"));
        }
    }
    for chip in c["chips"].values() {
        let gpu = chip.s("gpu_gen");
        if gpu == "unknown" && !chip.s("gpu_mapping_note").trim().is_empty() {
            continue;
        }
        if !c["gpus"].contains_key(gpu) {
            return Err(format!("chip {}: unresolved gpu_gen {gpu}", chip.s("id")));
        }
    }
    for board in c["boards"].values() {
        let chip = c["chips"]
            .get(board.s("chip"))
            .ok_or_else(|| format!("board {}: unknown chip {}", board.s("id"), board.s("chip")))?;
        if board.s("soc") != chip.s("soc") {
            return Err(format!("board {}: soc disagrees with chip", board.s("id")));
        }
    }
    for f in c["features"].values() {
        if let Value::Array(boards) = &f.fields["boards"] {
            let mut seen = BTreeSet::new();
            for id in boards.iter().filter_map(Value::string) {
                if !c["boards"].contains_key(id) || !seen.insert(id) {
                    return Err(format!(
                        "feature {}: unknown or repeated board {id}",
                        f.s("id")
                    ));
                }
            }
        }
        let doc = Path::new(f.s("spec_doc"));
        if doc.components().any(|c| !matches!(c, Component::Normal(_)))
            || doc.extension().and_then(|e| e.to_str()) != Some("md")
            || !apple.join(doc).is_file()
        {
            return Err(format!(
                "feature {}: invalid spec_doc {}",
                f.s("id"),
                doc.display()
            ));
        }
    }
    Ok(())
}
