use crate::catalog::{hex, identity, read_rows, SCHEMAS};
use crate::parser::{value, Row, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub fn soc(source: &str) -> Option<String> {
    let stem = source.strip_suffix(".dtsi")?;
    if !stem
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    let group = stem.split(['-', '_']).next()?.strip_prefix(['t', 'T'])?;
    if group.len() < 2
        || !group
            .trim_end_matches('x')
            .bytes()
            .all(|b| b.is_ascii_digit())
        || !group.starts_with(|c: char| c.is_ascii_digit())
    {
        return None;
    }
    Some(format!("T{group}"))
}

fn classify(node: &str, compat: &[Value]) -> String {
    let name = node.split('@').next().unwrap();
    let has = |suffix: &str| {
        compat
            .iter()
            .filter_map(Value::string)
            .any(|s| s.ends_with(suffix))
    };
    match name {
        "interrupt-controller" if has("aic") || has("aic2") || has("aic3") => "AIC",
        "serial" if has("dockchannel-uart") => "DockChannel-UART",
        "serial" => "UART",
        "watchdog" => "WDT",
        "smc" => "SMC",
        "sart" => "SART",
        "nvme" => "ANS2",
        "power-management" if has("-pmgr") || has(",pmgr") => "PMGR",
        "dcp" if has("dcpext") => "DCPext",
        "dcp" => "DCP",
        "gpu" => "GPU",
        "sep" => "SEP",
        "ane" | "neural-processor" => "ANE",
        "avd" => "AVD",
        "iommu" if has("-sart") => "SART",
        "iommu" => "DART",
        "i2s" | "mca" => "MCA",
        "fifo" if has("dockchannel") => "DockChannel",
        "phy" if has("atcphy") => "ATC-PHY",
        "usb" if has("dwc3") => "DWC3",
        other => other,
    }
    .into()
}

fn parse_line(
    s: &str,
    source: &str,
    counts: &mut BTreeMap<(String, String), i64>,
) -> Result<Row, String> {
    let soc = soc(source).ok_or("missing or malformed DTSI section")?;
    let rest = s
        .strip_prefix("0x")
        .ok_or("expected hexadecimal address")?
        .trim_start();
    let (digits, rest) = rest.split_once(char::is_whitespace).ok_or("missing node")?;
    let base = hex(&format!("0x{digits}"))?;
    let rest = rest.trim();
    let (node, raw) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let canonical;
    let node = if node.contains('@') {
        node
    } else {
        canonical = format!("{node}@{base:x}");
        &canonical
    };
    let (kind, addr) = node.split_once('@').unwrap();
    if kind.is_empty()
        || !kind
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b','))
        || addr.is_empty()
        || !addr.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("invalid node name".into());
    }
    let Value::Array(compat) = value(&format!("[{}]", raw.trim()))? else {
        unreachable!()
    };
    if !compat
        .iter()
        .all(|v| v.string().is_some_and(|s| !s.is_empty()))
    {
        return Err("expected compatible strings".into());
    }
    let subsystem = classify(node, &compat);
    let note = match kind {
        "power-controller" => {
            "Parent-relative power-state register. Resolve the parent PMGR range in the full tree."
        }
        "nvme" if node == "nvme@40000" && source == "t8132.dtsi" => {
            "Child address of the ANS bus. Translate its parent ranges before mapping."
        }
        _ if compat.is_empty() => {
            "No compatible in extract. Confirm memory region and ownership from the full tree."
        }
        _ => "DT unit address. Confirm reg extent, parent ranges and status in the board tree.",
    };
    let mut fields = BTreeMap::new();
    for (key, s) in [
        ("soc", soc),
        ("source_dtsi", source.into()),
        ("subsystem", subsystem),
        ("node", node.into()),
        ("base", format!("0x{base:x}")),
        ("confidence", "DT-VERIFIED".into()),
        ("notes", note.into()),
    ] {
        fields.insert(key.into(), Value::Str(s));
    }
    fields.insert("compatibles".into(), Value::Array(compat));
    let count = counts.entry((source.into(), node.into())).or_default();
    *count += 1;
    if *count > 1 {
        fields.insert("occurrence".into(), Value::Int(*count));
    }
    Ok(Row {
        section: "mmio".into(),
        line: 0,
        fields,
    })
}

pub fn ingest(extract: &Path, map: &Path) -> Result<String, String> {
    let existing = read_rows(map, &SCHEMAS[3])?;
    let data = fs::read_to_string(extract).map_err(|e| e.to_string())?;
    let mut counts = BTreeMap::new();
    let mut source = "";
    let mut out = String::new();
    for (i, s) in data.lines().map(str::trim).enumerate() {
        if let Some(header) = s.strip_prefix("## ") {
            source = header.trim();
            soc(source).ok_or_else(|| format!("line {}: invalid DTSI name", i + 1))?;
        } else if !s.is_empty() {
            let mut r =
                parse_line(s, source, &mut counts).map_err(|e| format!("line {}: {e}", i + 1))?;
            if let Some(old) = existing.get(&identity(&r)) {
                if hex(old.s("base"))? == hex(r.s("base"))?
                    && old.fields["compatibles"] == r.fields["compatibles"]
                {
                    continue;
                }
                // Preserve editorial metadata and optional fields when replacing a stanza.
                let mut merged = old.fields.clone();
                for k in ["base", "compatibles", "confidence", "subsystem"] {
                    merged.insert(k.into(), r.fields[k].clone());
                }
                r.fields = merged;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str("[[mmio]]\n");
            for k in [
                "soc",
                "source_dtsi",
                "subsystem",
                "node",
                "occurrence",
                "base",
                "compatibles",
                "confidence",
                "notes",
            ] {
                if let Some(v) = r.fields.remove(k) {
                    out.push_str(&format!("{k} = {v}\n"));
                }
            }
            for (k, v) in r.fields {
                out.push_str(&format!("{k} = {v}\n"));
            }
        }
    }
    Ok(out)
}
