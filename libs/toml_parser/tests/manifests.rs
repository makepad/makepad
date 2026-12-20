//! Workspace manifests and a split-bin fixture, parsed and spot-checked.
use makepad_toml_parser::{parse_toml, Toml, TomlDocument};

fn parse(text: &str) -> TomlDocument {
    parse_toml(text).unwrap_or_else(|e| panic!("manifest should parse: {e:?}"))
}

fn get_str<'a>(doc: &'a TomlDocument, path: &[&str]) -> Option<&'a str> {
    doc.get_path(path).and_then(Toml::as_str)
}

#[test]
fn root_workspace_manifest() {
    let doc = parse(include_str!("../../../Cargo.toml"));
    let members = doc
        .get_path(&["workspace", "members"])
        .and_then(Toml::as_array)
        .expect("workspace.members");
    assert!(members.iter().any(|m| m.as_str() == Some("apps/wm")));
    assert!(members.iter().any(|m| m.as_str() == Some("apps/browser")));
    assert!(members.len() > 50);
}

#[test]
fn mail_manifest_has_a_lib_and_two_split_bins() {
    // The two [[bin]] tables are separated by [features] and [dependencies]:
    // they still form one array.
    let doc = parse(r#"
[package]
name = "makepad-app-mail"

[lib]
name = "makepad_app_mail"
path = "src/lib.rs"

[[bin]]
name = "makepad-app-mail"
path = "src/main.rs"
required-features = ["standalone"]

[features]
default = ["standalone"]
standalone = []

[dependencies]
makepad-widgets = { path = "../../widgets", default-features = false }

[[bin]]
name = "mail-index"
path = "src/index_main.rs"
required-features = ["standalone"]
"#);
    assert_eq!(get_str(&doc, &["package", "name"]), Some("makepad-app-mail"));
    assert_eq!(get_str(&doc, &["lib", "name"]), Some("makepad_app_mail"));
    let bins = doc
        .get_path(&["bin"])
        .and_then(Toml::as_array_of_tables)
        .expect("[[bin]] entries");
    let names: Vec<&str> = bins.iter().map(|b| b["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["makepad-app-mail", "mail-index"]);
    assert_eq!(bins[0]["path"].as_str(), Some("src/main.rs"));
    assert_eq!(
        bins[1]["required-features"].as_array().and_then(|a| a[0].as_str()),
        Some("standalone")
    );
    assert_eq!(
        get_str(&doc, &["dependencies", "makepad-widgets", "path"]),
        Some("../../widgets")
    );
}

#[test]
fn package_metadata_through_dotted_keys() {
    let doc = parse(include_str!("../../../tools/cargo_makepad/Cargo.toml"));
    assert_eq!(get_str(&doc, &["package", "name"]), Some("cargo-makepad"));
    assert_eq!(
        get_str(&doc, &["package", "metadata", "makepad-check-platform"]),
        Some("desktop")
    );
    assert!(get_str(&doc, &["package", "metadata", "makepad-auto-version"]).is_some());

    let doc = parse(include_str!("../../../libs/rust_tokenizer/Cargo.toml"));
    assert_eq!(
        get_str(&doc, &["package", "metadata", "makepad-auto-version"]),
        Some("oD0L5c3G2VuWsqkFkpgKSat_PMo=")
    );
    assert_eq!(
        get_str(&doc, &["dependencies", "makepad-live-id", "version"]),
        Some("1.0.0")
    );
}
