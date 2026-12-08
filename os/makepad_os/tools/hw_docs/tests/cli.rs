#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

fn docs() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/hw")
}
fn cli(cmd: &str, args: &[&Path]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hw-docs"))
        .arg(cmd)
        .args(args)
        .output()
        .unwrap()
}
fn success(cmd: &str, args: &[&Path]) -> String {
    let output = cli(cmd, args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

// A minimal linked catalog under an owned directory. Each test can modify a record
// independently without copying the entire library or touching the working documents.
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        fs::create_dir_all(&parent).unwrap();
        let root = loop {
            let path = parent.join(format!(
                "catalog-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => break path,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("{e}"),
            }
        };
        let f = Self(root);
        fs::create_dir_all(f.catalog()).unwrap();
        for (file, field) in [
            ("chips", "id = \"m1\""),
            ("gpus", "id = \"G13G\""),
            ("boards", "id = \"j313\""),
            ("features", "id = \"boot\""),
            ("mmio_map", "node = \"interrupt-controller@23b100000\""),
        ] {
            let filename = format!("{file}.toml");
            let input = fs::read_to_string(docs().join("apple/catalog").join(&filename)).unwrap();
            let stanza = input
                .split("\n[[")
                .map(|s| s.trim_start_matches("[["))
                .find(|s| s.lines().any(|line| line == field))
                .unwrap();
            fs::write(f.catalog().join(filename), format!("[[{stanza}\n")).unwrap();
        }
        let doc="---\ndoc_id: boot\nplatform: apple\nlast_verified: 2026-12-06\nrevision: 1\nconfidence: PROVISIONAL\nupstream_baseline: test\napplies_to: T8103\n---\n\n[Related](catalog/chips.toml#chips)\n\n## Open Unknowns & Active RE Frontier\n\n## Revision Log\n";
        fs::write(f.0.join("apple/boot-and-memory.md"), doc).unwrap();
        f
    }
    fn catalog(&self) -> PathBuf {
        self.0.join("apple/catalog")
    }
    fn change(&self, file: &str, old: &str, new: &str) {
        let path = self.0.join("apple").join(file);
        let orig = fs::read_to_string(&path).unwrap();
        assert!(orig.contains(old), "fixture missing {old}");
        fs::write(path, orig.replacen(old, new, 1)).unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn repository_library_and_rendered_tables_agree() {
    assert!(success("check", &[&docs()]).contains("passed"));
    let out = success("render-matrix", &[&docs()]);
    let (registry, mmio) = out.split_once("## Core cross-SoC MMIO bases").unwrap();
    let soc = fs::read_to_string(docs().join("apple/soc-matrix.md")).unwrap();
    let bases = fs::read_to_string(docs().join("apple/mmio-bases.md")).unwrap();
    assert!(
        soc.contains(registry.trim()),
        "update SoC and GPU summary tables"
    );
    assert!(
        bases.contains(mmio.trim()),
        "update core address comparison"
    );
    assert!(
        soc.contains(success("render-matrix", &[&docs(), Path::new("--boards")]).trim()),
        "update board reference"
    );
    assert!(
        bases.contains(success("render-matrix", &[&docs(), Path::new("--mmio-detail")]).trim()),
        "update detailed MMIO maps"
    );
}

#[test]
fn stats_and_matrix_are_deterministic() {
    let f = Fixture::new();
    f.change("boot-and-memory.md", "[Related]", "[UNKNOWN] [Related]");
    let stats = success("stats", &[&f.0]);
    assert!(stats.contains("Inline Markdown tags (occurrences, including guides)\n  UNKNOWN: 1\n"));
    assert!(
        stats.starts_with("docs: 1\nchips: 1\ngpus: 1\nboards: 1\nMMIO entries: 1\nfeatures: 1\n")
    );
    let m = success("render-matrix", &[&f.0]);
    assert_eq!(m, success("render-matrix", &[&f.0]));
    assert!(m.contains("| M1 | T8103 | 4 |"));
    assert!(m.contains("| G13G | AGX2 | agx2 |"));
    assert!(m.contains("| T8103 | 0x23b100000 | — |"));
}

#[test]
fn rejects_broken_docs_schema_links_and_hygiene() {
    let private = format!("{}.{}.{}.{}", 10, 0, 0, 17);
    let license = ["G", "PL-3.0"].concat();
    let license_text = ["GNU General", "Public License"].join(" ");
    let sensitive_path = ["local", "agent_state", "capture"].join("/");
    for (file, old, new, diagnostic) in [
        ("boot-and-memory.md", "---", "", "frontmatter"),
        (
            "boot-and-memory.md",
            "Related](catalog/chips.toml#chips)",
            "Related](bad.md#test)",
            "broken relative link",
        ),
        (
            "boot-and-memory.md",
            "## Revision Log",
            "## Record",
            "closing sections",
        ),
        (
            "catalog/chips.toml",
            "name = \"M1\"",
            "name = \"M1\" # [spec](missing.md)",
            "broken relative link",
        ),
        ("boot-and-memory.md", "2026-12-06", "2025-02-29", "date"),
        (
            "catalog/boards.toml",
            "chip = \"m1\"",
            "chip = \"m7\"",
            "unknown chip",
        ),
        (
            "catalog/boards.toml",
            "soc = \"T8103\"",
            "soc = \"T8112\"",
            "disagrees",
        ),
        (
            "catalog/chips.toml",
            "gpu_gen = \"G13G\"",
            "gpu_gen = \"G13Q\"",
            "unresolved gpu_gen",
        ),
        (
            "catalog/gpus.toml",
            "ray_tracing = false",
            "ray_tracing = 0",
            "invalid ray_tracing",
        ),
        (
            "catalog/chips.toml",
            "aic_version = 1",
            "aic_version = 7",
            "controller",
        ),
        (
            "catalog/chips.toml",
            "last_verified =",
            "removed =",
            "missing last_verified",
        ),
        (
            "catalog/features.toml",
            "boards = []",
            "boards = [\"missing\"]",
            "scope",
        ),
        (
            "catalog/features.toml",
            "boot-and-memory.md",
            "../other.md",
            "spec_doc",
        ),
        (
            "catalog/mmio_map.toml",
            "base = \"0x23b100000\"",
            "base = \"0x-12\"",
            "hex base",
        ),
        (
            "catalog/mmio_map.toml",
            "DT-VERIFIED",
            "HARDWARE",
            "confidence",
        ),
        (
            "boot-and-memory.md",
            "Related",
            &private,
            "privacy or license",
        ),
        (
            "boot-and-memory.md",
            "Related",
            &license_text,
            "privacy or license",
        ),
        (
            "catalog/mmio_map.toml",
            "DT unit address",
            &license,
            "privacy or license",
        ),
        (
            "catalog/mmio_map.toml",
            "DT unit address",
            &sensitive_path,
            "privacy or license",
        ),
    ] {
        let f = Fixture::new();
        f.change(file, old, new);
        let result = cli("check", &[&f.0]);
        assert!(!result.status.success(), "{file}: {new}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains(diagnostic),
            "{file}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

#[test]
fn rejects_duplicate_ids_and_dangling_scoped_board() {
    let f = Fixture::new();
    let path = f.catalog().join("boards.toml");
    let board = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("{board}\n{board}")).unwrap();
    assert!(String::from_utf8(cli("check", &[&f.0]).stderr)
        .unwrap()
        .contains("duplicate record"));
    fs::write(path, board).unwrap();
    f.change(
        "catalog/features.toml",
        "applies_to_all = true",
        "applies_to_all = false",
    );
    f.change(
        "catalog/features.toml",
        "boards = []",
        "boards = [\"missing\"]",
    );
    assert!(String::from_utf8(cli("check", &[&f.0]).stderr)
        .unwrap()
        .contains("unknown or repeated board"));
    fs::write(f.catalog().join("gpus.toml"), "").unwrap();
    assert!(String::from_utf8(cli("check", &[&f.0]).stderr)
        .unwrap()
        .contains("gpus: empty catalog"));
}

#[test]
fn changelog_identifies_add_remove_and_evidence_promotion() {
    let old = Fixture::new();
    let new = Fixture::new();
    assert_eq!(
        success("diff-catalog", &[&old.catalog(), &new.catalog()]),
        ""
    );
    new.change("catalog/boards.toml", "j313", "j314");
    new.change(
        "catalog/chips.toml",
        "confidence = \"COMMUNITY-RE\"",
        "confidence = \"VERIFIED-HW\"",
    );
    assert_eq!(success("diff-catalog",&[&old.catalog(),&new.catalog()]),
        "- Modified chip m1: confidence promotion \"COMMUNITY-RE\" → \"VERIFIED-HW\"\n- Removed board j313\n- Added board j314\n");
}

#[test]
fn ingest_is_idempotent_and_preserves_distinct_occurrences() {
    let f = Fixture::new();
    let map = f.catalog().join("mmio_map.toml");
    let extract = f.0.join("dt.txt");
    let baseline="## t8103.dtsi\n  0x 23b100000 interrupt-controller@23b100000 \"apple,t8103-aic\", \"apple,aic\"\n";
    fs::write(&extract, baseline).unwrap();
    assert_eq!(success("ingest-dtsi", &[&extract, &map]), "");
    let repeated="## t6050-peripherals.dtsi\n0x  100 power-controller@100 \"apple,t6050-pmgr-pwrstate\"\n0x100 power-controller@100 \"apple,t6050-pmgr-pwrstate\"\n0x30de00000 smc-firmware@30de00000\n";
    fs::write(&extract, format!("{baseline}{repeated}")).unwrap();
    let delta = success("ingest-dtsi", &[&extract, &map]);
    assert_eq!(delta, success("ingest-dtsi", &[&extract, &map]));
    assert_eq!(delta.matches("[[mmio]]").count(), 3);
    assert_eq!(delta.matches("occurrence = 2").count(), 1);
    assert!(delta.contains("compatibles = []"));
    assert!(!delta.contains("interrupt-controller"));
    let original = fs::read_to_string(&map).unwrap();
    fs::write(&map, format!("{original}\n{delta}")).unwrap();
    assert_eq!(success("ingest-dtsi", &[&extract, &map]), "");
    fs::write(
        &extract,
        baseline.replace("\"apple,aic\"", "\"apple,observed\""),
    )
    .unwrap();
    let revised = success("ingest-dtsi", &[&extract, &map]);
    assert_eq!(revised.matches("[[mmio]]").count(), 1);
    assert!(revised.contains("compatibles = [\"apple,t8103-aic\", \"apple,observed\"]"));
    fs::write(&extract, format!("{baseline}bad row")).unwrap();
    let result = cli("ingest-dtsi", &[&extract, &map]);
    assert!(!result.status.success() && result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("line 3"));
}
