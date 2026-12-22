// corpus: cargo it tests the build script module through relax_base
use relax_base::{json, resolve, srchash, Session};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[path = "../../build_stamp.rs"]
pub mod build_stamp;

struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("clean up fixture workspace");
    }
}

#[test]
fn the_stamp_records_the_features_the_package_build_compiles_not_the_workspace_s() {
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("build-stamp-{}-{nonce}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let workspace = Workspace(dir);
    let root = &workspace.0;
    fs::write(root.join("Cargo.toml"), r#"[workspace]
resolver = "2"
members = ["app", "leaf", "other", "opt", "renamed", "with space"]
"#).unwrap();
    for (name, manifest) in [
        ("app", r#"
[dependencies]
leaf = { path = "../leaf", features = ["plain"] }
first = { path = "../renamed" }
second = { path = "../with space" }
[build-dependencies]
leaf = { path = "../leaf", features = ["hostonly"] }
"#),
        ("leaf", r#"
[features]
extra = ["dep:opt"]
hostonly = []
plain = []
[dependencies]
opt = { path = "../opt", optional = true }
"#),
        ("other", r#"
[dev-dependencies]
leaf = { path = "../leaf", features = ["extra"] }
"#),
        ("opt", ""),
        ("first", ""),
        ("second", ""),
    ] {
        let folder = match name { "first" => "renamed", "second" => "with space", other => other };
        let pkg = root.join(folder);
        fs::create_dir_all(pkg.join("src")).unwrap();
        fs::write(pkg.join("src/lib.rs"), "").unwrap();
        fs::write(pkg.join("Cargo.toml"), format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{manifest}"
        )).unwrap();
    }
    fs::write(root.join("app/build.rs"), "fn main() {}").unwrap();

    let app = root.join("app");
    let scratch = root.join("unit-graph");
    let cargo = build_stamp::graph_with(&app, "cargo", "", Some(&[]), &scratch, None);
    let properties = |g: &build_stamp::Graph| {
        let leaf = g.pkgs.iter().find(|p| p.name == "leaf");
        let reached = g.pkgs.get(g.root).map(|_| g.closure(g.root));
        let joined = |name, folder: &str| g.pkgs.iter().any(|p| p.name == name &&
            fs::canonicalize(&p.dir).unwrap() == root.join(folder).canonicalize().unwrap());
        [
            (leaf.is_some_and(|p| p.features.iter().any(|f| f == "plain")), "the target's plain feature must be kept"),
            (leaf.is_some_and(|p| !p.features.iter().any(|f| f == "extra")), "the target leaf must exclude the workspace member's dev-only feature"),
            (leaf.is_some_and(|p| !p.features.iter().any(|f| f == "hostonly")), "the target leaf must exclude the host-only feature"),
            (reached.is_some_and(|c| c.iter().all(|&i| g.pkgs[i].name != "opt")), "app's closure must exclude the dev-only optional package"),
            (joined("first", "renamed"), "a package named differently from its folder must join by folder"),
            (joined("second", "with space"), "a package in a folder with a space must join by folder"),
        ]
    };
    let cargo_checks = properties(&cargo);
    assert!(cargo_checks[0].0, "Cargo: {}", cargo_checks[0].1);
    let failures = |checks: &[(bool, &'static str)]| checks.iter().filter_map(|(ok, why)| (!ok).then_some(*why)).collect::<Vec<_>>();
    let broken = failures(&cargo_checks[1..]);
    assert!(broken.is_empty(), "Cargo: {}", broken.join("\n"));

    let session = std::sync::Arc::new(Session::default());
    let units = resolve::unit_graph(&session, root.to_str().unwrap(), "app", &[]).unwrap();
    let file = root.join("units.json");
    fs::write(&file, units.to_json()).unwrap();
    let relax = build_stamp::graph_with(&app, "cargo", "", None, &scratch, Some(&file));
    let mut broken = failures(&properties(&relax));
    let packages = |g: &build_stamp::Graph| g.pkgs.iter().map(|p| {
        let features: BTreeSet<_> = p.features.iter().cloned().collect();
        let deps: BTreeSet<_> = p.deps.iter().map(|&i| g.pkgs[i].name.clone()).collect();
        (p.name.clone(), p.version.clone(), features, deps, p.proc_macro)
    }).collect::<BTreeSet<_>>();
    let (cargo, relax) = (packages(&cargo), packages(&relax));
    if cargo != relax { broken.push("Cargo and Relax must resolve the same graph"); }
    assert!(broken.is_empty(), "{}\nonly in Cargo: {:?}\nonly in Relax: {:?}",
        broken.join("\n"), cargo.difference(&relax).collect::<Vec<_>>(), relax.difference(&cargo).collect::<Vec<_>>());

    let units = resolve::unit_graph(&session, root.to_str().unwrap(), "app", &["--lib".to_string()]).unwrap();
    let lib_test_file = root.join("lib-test-units.json");
    fs::write(&lib_test_file, units.to_json()).unwrap();
    let lib_test = build_stamp::graph_with(&app, "cargo", "", None, &scratch, Some(&lib_test_file));
    assert_eq!(lib_test.pkgs[lib_test.root].name, "app", "the lib-test stamp must be rooted at app");
    for (ok, why) in properties(&lib_test) {
        assert!(ok, "Relax --lib: {why}");
    }
    assert_eq!(packages(&lib_test), cargo, "the lib-test and Cargo package builds must resolve the same packages");
}
