use crate::catalog::{Catalog, LEVELS, SCHEMAS};
use crate::parser::Row;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

fn table(
    out: &mut String,
    title: &str,
    headers: &[&str],
    rows: impl IntoIterator<Item = Vec<String>>,
) {
    writeln!(out, "## {title}\n").unwrap();
    table_rows(out, headers, rows);
}

fn table_rows(out: &mut String, headers: &[&str], rows: impl IntoIterator<Item = Vec<String>>) {
    writeln!(out, "| {} |", headers.join(" | ")).unwrap();
    writeln!(out, "|{}|", vec!["---"; headers.len()].join("|")).unwrap();
    for row in rows {
        let cells: Vec<_> = row
            .into_iter()
            .map(|s| {
                if s.is_empty() {
                    "—".into()
                } else {
                    s.replace('|', "\\|").replace('\n', " ")
                }
            })
            .collect();
        writeln!(out, "| {} |", cells.join(" | ")).unwrap();
    }
    out.push('\n');
}

const CORE: [&str; 12] = [
    "AIC", "UART", "PMGR", "WDT", "SMC", "SART", "ANS2", "DCP", "GPU", "SEP", "ANE", "AVD",
];

pub fn matrix(c: &Catalog) -> String {
    let mut out = String::new();
    let mut chips: Vec<&Row> = c["chips"].values().collect();
    chips.sort_by_key(|r| (r.cell("year"), r.cell("id")));
    table(
        &mut out,
        "Chips",
        &[
            "Chip",
            "SoC",
            "P",
            "M",
            "E",
            "P architecture",
            "M architecture",
            "E architecture",
            "Max MHz P/M/E",
            "GPU",
            "ISA",
            "GPU cores",
            "Stub / DT ABI",
        ],
        chips.iter().map(|r| {
            let mut cells: Vec<_> = [
                "name",
                "soc",
                "p_cores",
                "m_cores",
                "e_cores",
                "p_core_arch",
                "m_core_arch",
                "e_core_arch",
            ]
            .iter()
            .map(|k| r.cell(k))
            .collect();
            cells.push(
                ["p_max_mhz", "m_max_mhz", "e_max_mhz"]
                    .map(|k| {
                        r.fields
                            .get(k)
                            .map(|v| v.display())
                            .unwrap_or_else(|| "—".into())
                    })
                    .join(" / "),
            );
            cells.extend(["gpu_gen", "gpu_isa", "gpu_cores", "firmware_abis"].map(|k| r.cell(k)));
            cells
        }),
    );
    table(
        &mut out,
        "GPUs",
        &[
            "ID",
            "ISA",
            "Path",
            "Firmware ABIs",
            "Ray tracing",
            "Mesh",
            "Cooperative matrix",
            "Neural accelerators",
        ],
        c["gpus"].values().map(|r| {
            [
                "id",
                "isa",
                "path",
                "firmware_abis",
                "ray_tracing",
                "mesh_shading",
                "cooperative_matrix",
                "neural_accelerators",
            ]
            .iter()
            .map(|k| r.cell(k))
            .collect()
        }),
    );
    let mut socs: BTreeMap<&str, BTreeMap<&str, BTreeSet<u64>>> = BTreeMap::new();
    for r in c["mmio_map"].values() {
        let group = socs.entry(r.s("soc")).or_default();
        if CORE.contains(&r.s("subsystem")) {
            group
                .entry(r.s("subsystem"))
                .or_default()
                .insert(crate::catalog::hex(r.s("base")).unwrap());
        }
    }
    let mut headers = vec!["SoC"];
    headers.extend(CORE);
    table(
        &mut out,
        "Core cross-SoC MMIO bases",
        &headers,
        socs.into_iter().map(|(soc, map)| {
            let mut cells = vec![soc.into()];
            for key in CORE {
                cells.push(
                    map.get(key)
                        .into_iter()
                        .flatten()
                        .map(|v| format!("0x{v:x}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
            cells
        }),
    );
    out
}

pub fn boards(c: &Catalog) -> String {
    let mut out = String::new();
    table(
        &mut out,
        "Board reference",
        &[
            "Board",
            "Product",
            "SoC",
            "Chip ID",
            "Model",
            "Panel pixels",
            "Max Hz",
            "Ext. displays",
            "ADT versions",
        ],
        c["boards"].values().map(|r| {
            [
                "id",
                "name",
                "soc",
                "chip",
                "apple_model",
                "display_res",
                "refresh_max_hz",
                "external_displays_max",
                "adt_versions",
            ]
            .map(|k| r.cell(k))
            .to_vec()
        }),
    );
    out
}

pub fn address_map(c: &Catalog) -> String {
    // Preserve all occurrences of identical unit addresses; the extract elides parents.
    let mut groups = BTreeMap::new();
    for row in c["mmio_map"].values() {
        let key = (
            row.s("soc"),
            row.s("source_dtsi"),
            row.s("node").split('@').next().unwrap(),
            row.cell("compatibles"),
        );
        groups
            .entry(key)
            .or_insert_with(Vec::new)
            .push(crate::catalog::hex(row.s("base")).unwrap());
    }
    let mut result=String::from("## Per-SoC register and bus maps\n\nAddresses are hexadecimal DT unit addresses. Repeated values preserve separate extract rows. Resolve the parent and reg size in the board tree.\n");
    let mut last_source = "";
    let mut last_soc = "";
    for ((soc, source, node, compat), mut addresses) in groups {
        if last_soc != soc {
            writeln!(result, "\n### {soc}").unwrap();
            last_soc = soc;
        }
        if last_source != source {
            writeln!(result,"\n{source}\n\n| Node type | Unit addresses | Compatibles in probe order |\n|---|---|---|").unwrap();
            last_source = source;
        }
        addresses.sort_unstable();
        let compat = if compat.is_empty() {
            "unreported"
        } else {
            &compat
        };
        for chunk in addresses.chunks(8) {
            let bases = chunk
                .iter()
                .map(|n| format!("0x{n:x}"))
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(result, "| {node} | {bases} | {compat} |").unwrap();
        }
    }
    result
}

pub fn diff(a: &Catalog, b: &Catalog) -> String {
    let mut out = String::new();
    for s in &SCHEMAS {
        let old = &a[s.file];
        let new = &b[s.file];
        for id in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
            match (old.get(id), new.get(id)) {
                (Some(x), Some(y)) if x.fields != y.fields => {
                    let mut changes = Vec::new();
                    for k in x
                        .fields
                        .keys()
                        .chain(y.fields.keys())
                        .collect::<BTreeSet<_>>()
                    {
                        if x.fields.get(k) == y.fields.get(k) {
                            continue;
                        }
                        let show = |r: &Row| {
                            r.fields
                                .get(k)
                                .map(ToString::to_string)
                                .unwrap_or_else(|| "absent".into())
                        };
                        let label = if k == "confidence"
                            && LEVELS.iter().position(|s| *s == y.s(k))
                                > LEVELS.iter().position(|s| *s == x.s(k))
                        {
                            "confidence promotion"
                        } else {
                            k
                        };
                        changes.push(format!("{label} {} → {}", show(x), show(y)));
                    }
                    writeln!(out, "- Modified {} {id}: {}", s.section, changes.join(", ")).unwrap();
                }
                (None, Some(_)) => writeln!(out, "- Added {} {id}", s.section).unwrap(),
                (Some(_), None) => writeln!(out, "- Removed {} {id}", s.section).unwrap(),
                _ => (),
            }
        }
    }
    out
}
