use super::*;
use std::{fs, path::PathBuf};

const ENV: &[(&str, &str)] = &[
    ("GIT_AUTHOR_NAME", "Fixture"),
    ("GIT_AUTHOR_EMAIL", "fixture@example.com"),
    ("GIT_COMMITTER_NAME", "Fixture"),
    ("GIT_COMMITTER_EMAIL", "fixture@example.com"),
];

/// A throwaway repository in the system's temporary directory.
struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Fixture {
        let dir = std::env::temp_dir().join(format!("source-slice-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"], None, ENV).unwrap();
        Fixture { dir }
    }
    fn write(&self, path: &str, text: &str) {
        let path = self.dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fn run(&self, args: &[&str]) -> String {
        text(git(&self.dir, args, None, ENV).unwrap()).unwrap()
    }
    fn commit(&self) -> String {
        self.run(&["add", "-A"]);
        self.run(&["-c", "commit.gpgsign=false", "commit", "-q", "--allow-empty", "-m", "fixture"]);
        self.run(&["rev-parse", "HEAD"])
    }
    fn files(&self, commit: &str) -> Vec<String> {
        self.run(&["ls-tree", "-r", "--name-only", commit]).lines().map(str::to_owned).collect()
    }
    fn show(&self, spec: &str) -> String {
        String::from_utf8(git(&self.dir, &["cat-file", "blob", spec], None, &[]).unwrap()).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn package(name: &str, rest: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{rest}")
}

fn roots(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

/// The commercial repository's shape: a members package at the root, Stage
/// with Amp and its libraries, Scope with its own deps, and repository files
/// no slice ships.
fn commercial(name: &str) -> Fixture {
    let f = Fixture::new(name);
    f.write(
        "Cargo.toml",
        &package(
            "makepad-commercial-members",
            "publish = false\n[target.'cfg(any())'.dependencies]\nmakepad-amp = { path = \"stage/apps/amp\" }\nmakepad-scope = { path = \"scope\" }\nmakepad-stage = { path = \"stage/app\" }\n",
        ),
    );
    f.write("src/lib.rs", "");
    f.write("README.md", "private\n");
    f.write("slices.json", "{\"amp\":[\"makepad-amp\"],\"scope\":[\"makepad-scope\"]}\n");
    f.write("local/notes.txt", "private notes\n");
    f.write(
        "stage/apps/amp/Cargo.toml",
        &package(
            "makepad-amp",
            "[[bin]]\nname = \"makepad-amp\"\npath = \"src/main.rs\"\n\
             [dependencies]\n\
             makepad-widgets = { path = \"../../../../widgets\", default-features = false }\n\
             milkdrop = { path = \"../../libs/milkdrop\" }\n\
             serde = \"1\"\n\
             [dependencies.visuals]\npath = \"../../libs/visuals\"\n\
             [build-dependencies]\namp-build = { path = \"../../libs/amp_build\" }\n\
             [target.'cfg(windows)'.dependencies]\namp-win = { path = \"../../libs/amp_win\" }\n\
             [target.'cfg(unix)'.build-dependencies]\namp-unix-build = { path = \"../../libs/amp_unix_build\" }\n\
             [dev-dependencies]\nstage-test = { path = \"../../libs/stage_test\" }\n\
             [package.metadata.commercial]\ninclude = [\"../../resources/effects\", \"../../shared.txt\"]\n",
        ),
    );
    f.write(
        "stage/apps/amp/src/main.rs",
        "const A: &str = include_str!(\"../../../resources/effects/a.glsl\");\n\
         const S: &str = include_str!(\"../../../resources/secret.txt\");\n\
         const W: &str = include_str!(\"../../../../../widgets/x.rs\");\n\
         // const C: &str = include_str!(\"../../../resources/commented.txt\");\n\
         const M: &[u8] = include_bytes!(\"../../../libs/milkdrop/src/table.bin\");\n\
         fn main() {\n\
             let _ = crate_resource(\"self:resources/icon.svg\");\n\
             let _ = crate_resource(\"self:../../resources/effects/b.glsl\");\n\
             let _ = crate_resource(\"self:../../resources/secret.txt\");\n\
             let _ = crate_resource(\"makepad_widgets:resources/Inter.ttf\");\n\
             let _ = crate_resource(\"makepad_scope:resources/logo.svg\");\n\
         }\n",
    );
    f.write("stage/apps/amp/src/ui.splash", "icon: crate_resource(\"self:../../app/resources/stage.svg\")\n");
    f.write("stage/apps/amp/build.rs", "fn main() { let _ = (\"../../resources/effects\", \"../../resources/build-only.txt\"); }\n");
    f.write("stage/apps/amp/resources/icon.svg", "<svg/>\n");
    f.write("stage/apps/amp/tests/fixture/Cargo.toml", &package("amp-fixture", ""));
    f.write("stage/apps/amp/tests/fixture/src/lib.rs", "");
    f.write("stage/apps/amp/tests/smoke.rs", "#[test] fn t() {}\n");
    f.write("stage/libs/milkdrop/Cargo.toml", &package("milkdrop", "[dependencies]\nshared = { path = \"../shared\", optional = true }\n"));
    f.write("stage/libs/milkdrop/src/lib.rs", "");
    f.write("stage/libs/milkdrop/src/table.bin", "bin");
    f.write("stage/libs/shared/Cargo.toml", &package("stage-shared", ""));
    f.write("stage/libs/shared/src/lib.rs", "");
    f.write("stage/libs/visuals/Cargo.toml", &package("visuals", ""));
    f.write("stage/libs/visuals/src/lib.rs", "");
    f.write("stage/libs/amp_build/Cargo.toml", &package("amp-build", ""));
    f.write("stage/libs/amp_build/src/lib.rs", "");
    f.write("stage/libs/amp_win/Cargo.toml", &package("amp-win", ""));
    f.write("stage/libs/amp_win/src/lib.rs", "");
    f.write("stage/libs/amp_unix_build/Cargo.toml", &package("amp-unix-build", ""));
    f.write("stage/libs/amp_unix_build/src/lib.rs", "");
    f.write("stage/libs/stage_test/Cargo.toml", &package("stage-test", ""));
    f.write("stage/libs/stage_test/src/lib.rs", "");
    f.write("stage/resources/effects/a.glsl", "void main(){}\n");
    f.write("stage/resources/effects/b.glsl", "void main(){}\n");
    f.write("stage/resources/secret.txt", "stage only\n");
    f.write("stage/resources/build-only.txt", "x\n");
    f.write("stage/shared.txt", "shared\n");
    f.write("stage/app/Cargo.toml", &package("makepad-stage", "[dependencies]\nmilkdrop = { path = \"../libs/milkdrop\" }\n"));
    f.write("stage/app/src/main.rs", "fn main() {}\n");
    f.write("stage/app/resources/stage.svg", "<svg/>\n");
    f.write(
        "scope/Cargo.toml",
        &package(
            "makepad-scope",
            "[features]\n\
             default = [\"internal\"]\n\
             internal = [\"dep:scope-internal\", \"scope-dep/extra\"]\n\
             via = [\"scope-via/x\"]\n\
             weak = [\"scope-weak?/x\"]\n\
             all = [\"internal\", \"via\"]\n\
             [dependencies]\n\
             scope-dep = { path = \"deps/scope_dep\" }\n\
             makepad-widgets = { path = \"../../../widgets\" }\n\
             scope-via = { path = \"deps/via\", optional = true }\n\
             scope-weak = { path = \"deps/weak\", optional = true }\n\
             serde = { version = \"1\", optional = true }\n\
             [target.'cfg(unix)'.dependencies]\n\
             scope-internal = { path = \"deps/internal\", optional = true }\n\
             scope-extra = { path = \"deps/extra\", optional = true }\n",
        ),
    );
    f.write("scope/src/main.rs", "fn main() {}\n");
    f.write("scope/resources/logo.svg", "<svg/>\n");
    f.write("scope/deps/scope_dep/Cargo.toml", &package("scope-dep", ""));
    f.write("scope/deps/scope_dep/src/lib.rs", "");
    f.write(
        "scope/deps/extra/Cargo.toml",
        &package("scope-extra", "[features]\ndefault = [\"fast\"]\nfast = []\n[dependencies]\nlog = { version = \"0.4\", optional = true }\n"),
    );
    f.write("scope/deps/extra/src/lib.rs", "pub mod tables;\n");
    f.write("scope/deps/extra/src/tables.rs", "// the tables\n");
    for dep in ["via", "weak"] {
        f.write(&format!("scope/deps/{dep}/Cargo.toml"), &package(&format!("scope-{dep}"), ""));
        f.write(&format!("scope/deps/{dep}/src/lib.rs"), "");
    }
    f.write(
        "scope/deps/internal/Cargo.toml",
        &package("scope-internal", "[features]\ndefault = [\"rows\"]\nrows = [\"dep:rows\"]\n[dependencies]\nrows = { path = \"../rows\", optional = true }\nlog = { version = \"0.4\", optional = true }\n"),
    );
    f.write("scope/deps/internal/src/lib.rs", "pub mod agents;\n");
    f.write("scope/deps/internal/src/agents.rs", "// the agents\n");
    f.write("scope/deps/rows/Cargo.toml", &package("scope-rows", ""));
    f.write("scope/deps/rows/src/lib.rs", "");
    f.write("scope/ci.splash", "nil\n");
    f
}

#[test]
fn closure_follows_normal_build_and_target_dependencies_but_not_dev_or_external_ones() {
    let f = commercial("closure");
    let commit = f.commit();
    let source = Source::load(&f.dir, &commit).unwrap();
    let names: Vec<&str> = source.closure(&roots(&["makepad-amp"]), &[]).unwrap().iter().map(|c| c.name.as_str()).collect();
    // stage-test is a dev-dependency, makepad-widgets leaves the repository,
    // serde is from crates.io; everything else is reached, the dotted-table,
    // build and both target tables included, and a non-root crate's optional
    // dependency (milkdrop's stage-shared).
    assert_eq!(names, vec!["makepad-amp", "amp-build", "amp-unix-build", "amp-win", "milkdrop", "stage-shared", "visuals"]);
    let scope: Vec<&str> = source.closure(&roots(&["makepad-scope"]), &[]).unwrap().iter().map(|c| c.name.as_str()).collect();
    // Scope's own features name scope-internal (and so its scope-rows) and
    // scope-via: they come along without slice features.
    assert_eq!(scope, vec!["makepad-scope", "scope-internal", "scope-rows", "scope-dep", "scope-via"]);
    let both = source.closure(&roots(&["makepad-scope", "makepad-amp"]), &[]).unwrap();
    assert_eq!(both.len(), 12, "without features, the optional dependencies Scope's features name come along and the others stay out");
    assert!(source.closure(&roots(&["makepad-nothing"]), &[]).unwrap_err().contains("No package makepad-nothing"));
    assert!(source.closure(&[], &[]).is_err());
    assert!(source.closure(&roots(&["makepad-commercial-members"]), &[]).unwrap_err().contains("root package"));
}

#[test]
fn a_slice_holds_exactly_its_crates_their_includes_and_the_generated_members_package() {
    let f = commercial("tree");
    let commit = f.commit();
    let slice = slice(&f.dir, &commit, "amp", &roots(&["makepad-amp"]), &[]).unwrap();
    let files = f.files(&slice.commit);
    let expected = [
        "Cargo.toml",
        "src/lib.rs",
        "stage/apps/amp/Cargo.toml",
        "stage/apps/amp/build.rs",
        "stage/apps/amp/resources/icon.svg",
        "stage/apps/amp/src/main.rs",
        "stage/apps/amp/src/ui.splash",
        "stage/apps/amp/tests/smoke.rs",
        "stage/libs/amp_build/Cargo.toml",
        "stage/libs/amp_build/src/lib.rs",
        "stage/libs/amp_unix_build/Cargo.toml",
        "stage/libs/amp_unix_build/src/lib.rs",
        "stage/libs/amp_win/Cargo.toml",
        "stage/libs/amp_win/src/lib.rs",
        "stage/libs/milkdrop/Cargo.toml",
        "stage/libs/milkdrop/src/lib.rs",
        "stage/libs/milkdrop/src/table.bin",
        "stage/libs/shared/Cargo.toml",
        "stage/libs/shared/src/lib.rs",
        "stage/libs/visuals/Cargo.toml",
        "stage/libs/visuals/src/lib.rs",
        "stage/resources/effects/a.glsl",
        "stage/resources/effects/b.glsl",
        "stage/shared.txt",
    ];
    assert_eq!(files, expected, "the nested fixture package, dev-dependencies, Scope, Stage's app, repository files and local/ stay out");
    assert_eq!(slice.files, expected.len() as u64);
    assert_eq!(slice.crates.len(), 7);
    let manifest = f.show(&format!("{}:Cargo.toml", slice.commit));
    assert_eq!(manifest, members_manifest(&slice.crates));
    assert!(manifest.contains("\n[target.'cfg(any())'.dependencies]\n\"amp-build\" = { path = \"stage/libs/amp_build\" }\n"));
    assert!(manifest.contains("\n\"makepad-amp\" = { path = \"stage/apps/amp\" }\n"));
    assert!(manifest.contains("name = \"makepad-commercial-members\""));
    assert!(!manifest.contains("makepad-scope") && !manifest.contains("makepad-stage\""));
    // The generated manifest reads as the members package it claims to be.
    let doc = parse_toml(&manifest).unwrap();
    let members = doc.get_path(&["target", "cfg(any())", "dependencies"]).and_then(Toml::as_table).unwrap();
    assert_eq!(members.len(), 7);
    assert_eq!(members["milkdrop"].as_table().unwrap()["path"].as_str(), Some("stage/libs/milkdrop"));
    assert_eq!(f.show(&format!("{}:src/lib.rs", slice.commit)), "");
    // Unchanged blobs keep their identity: the slice ships the source's files.
    assert_eq!(f.run(&["rev-parse", &format!("{}:stage/libs/milkdrop", slice.commit)]), f.run(&["rev-parse", &format!("{commit}:stage/libs/milkdrop")]));

    let scope = super::slice(&f.dir, &commit, "scope", &roots(&["makepad-scope"]), &[]).unwrap();
    assert_eq!(
        f.files(&scope.commit),
        vec![
            "Cargo.toml",
            "scope/Cargo.toml",
            "scope/ci.splash",
            "scope/deps/extra/Cargo.toml",
            "scope/deps/extra/src/lib.rs",
            "scope/deps/internal/Cargo.toml",
            "scope/deps/internal/src/agents.rs",
            "scope/deps/internal/src/lib.rs",
            "scope/deps/rows/Cargo.toml",
            "scope/deps/rows/src/lib.rs",
            "scope/deps/scope_dep/Cargo.toml",
            "scope/deps/scope_dep/src/lib.rs",
            "scope/deps/via/Cargo.toml",
            "scope/deps/via/src/lib.rs",
            "scope/deps/weak/Cargo.toml",
            "scope/deps/weak/src/lib.rs",
            "scope/resources/logo.svg",
            "scope/src/main.rs",
            "src/lib.rs"
        ],
        "the optional dependencies Scope's features name ship (scope-internal with its scope-rows, scope-via); the two only an implicit or a weak feature reaches are placeholders"
    );
    assert_eq!(scope.placeholders.len(), 2);
    assert_eq!(scope.files, 19);
}

#[test]
fn the_slice_commit_is_parentless_fixed_and_deterministic() {
    let f = commercial("determinism");
    let commit = f.commit();
    let a = slice(&f.dir, &commit, "amp", &roots(&["makepad-amp"]), &[]).unwrap();
    let b = slice(&f.dir, &commit, "amp", &roots(&["makepad-amp"]), &[]).unwrap();
    assert_eq!(a, b);
    assert_eq!(a.source, commit);
    let raw = f.run(&["cat-file", "commit", &a.commit]);
    assert!(!raw.contains("\nparent "), "{raw}");
    assert!(raw.contains("\nauthor Makepad <info@makepad.nl> 0 +0000\ncommitter Makepad <info@makepad.nl> 0 +0000\n"), "{raw}");
    assert!(raw.ends_with(&format!("\n\ncommercial {} amp", &commit[..12])), "{raw}");
    assert!(!raw.contains("fixture"), "nothing of the source commit's message: {raw}");
    // Another app name is another commit over the same tree.
    let c = slice(&f.dir, &commit, "music", &roots(&["makepad-amp"]), &[]).unwrap();
    assert_ne!(a.commit, c.commit);
    assert_eq!(f.run(&["rev-parse", &format!("{}^{{tree}}", a.commit)]), f.run(&["rev-parse", &format!("{}^{{tree}}", c.commit)]));
    // A shallow bare clone elsewhere (what the server fetches) cuts the same commit.
    let bare = std::env::temp_dir().join(format!("source-slice-determinism-bare-{}", std::process::id()));
    let _ = fs::remove_dir_all(&bare);
    let url = format!("file://{}", f.dir.display());
    git(Path::new("/"), &["clone", "-q", "--bare", "--depth=1", &url, &bare.display().to_string()], None, ENV).unwrap();
    let d = slice(&bare, &commit, "amp", &roots(&["makepad-amp"]), &[]).unwrap();
    fs::remove_dir_all(&bare).unwrap();
    assert_eq!(a.commit, d.commit);
    // Changing a file outside the slice changes its source commit only.
    f.write("scope/src/main.rs", "fn main() { println!(); }\n");
    let next = f.commit();
    let e = slice(&f.dir, &next, "amp", &roots(&["makepad-amp"]), &[]).unwrap();
    assert_eq!(f.run(&["rev-parse", &format!("{}^{{tree}}", a.commit)]), f.run(&["rev-parse", &format!("{}^{{tree}}", e.commit)]));
    assert_ne!(a.commit, e.commit, "the message names the source commit");
}

#[test]
fn includes_must_exist_inside_the_repository_and_path_dependencies_must_be_packages() {
    let f = commercial("errors");
    f.write("stage/libs/visuals/Cargo.toml", &package("visuals", "[package.metadata.commercial]\ninclude = [\"../../../../outside\"]\n"));
    let commit = f.commit();
    let error = slice(&f.dir, &commit, "amp", &roots(&["makepad-amp"]), &[]).unwrap_err();
    assert!(error.contains("outside the repository"), "{error}");

    f.write("stage/libs/visuals/Cargo.toml", &package("visuals", "[package.metadata.commercial]\ninclude = [\"../../resources/missing\"]\n"));
    let commit = f.commit();
    let error = slice(&f.dir, &commit, "amp", &roots(&["makepad-amp"]), &[]).unwrap_err();
    assert!(error.contains("does not exist"), "{error}");

    f.write("stage/libs/visuals/Cargo.toml", &package("visuals", "[dependencies]\nplain = { path = \"../../resources\" }\n"));
    let commit = f.commit();
    let error = slice(&f.dir, &commit, "amp", &roots(&["makepad-amp"]), &[]).unwrap_err();
    assert!(error.contains("stage/resources, which has no package Cargo.toml"), "{error}");

    f.write("stage/libs/visuals/Cargo.toml", &package("visuals", "[dependencies]\ngone = { path = \"../gone\" }\n"));
    let commit = f.commit();
    let error = slice(&f.dir, &commit, "amp", &roots(&["makepad-amp"]), &[]).unwrap_err();
    assert!(error.contains("stage/libs/gone, which does not exist"), "{error}");

    // A dev-dependency's path is never looked at.
    f.write("stage/libs/visuals/Cargo.toml", &package("visuals", "[dev-dependencies]\ngone = { path = \"../gone\" }\n"));
    let commit = f.commit();
    slice(&f.dir, &commit, "amp", &roots(&["makepad-amp"]), &[]).unwrap();
}

#[cfg(unix)]
#[test]
fn symbolic_links_and_submodules_in_a_slice_are_refused() {
    let f = commercial("links");
    std::os::unix::fs::symlink("../../../README.md", f.dir.join("stage/libs/visuals/readme")).unwrap();
    let commit = f.commit();
    let error = slice(&f.dir, &commit, "amp", &roots(&["makepad-amp"]), &[]).unwrap_err();
    assert!(error.contains("stage/libs/visuals/readme is a symbolic link"), "{error}");
    // Outside the slice it does not matter.
    slice(&f.dir, &commit, "scope", &roots(&["makepad-scope"]), &[]).unwrap();

    fs::remove_file(f.dir.join("stage/libs/visuals/readme")).unwrap();
    f.commit();
    f.run(&["update-index", "--add", "--cacheinfo", &format!("160000,{commit},scope/deps/vendored")]);
    f.run(&["-c", "commit.gpgsign=false", "commit", "-q", "-m", "submodule"]);
    let commit = f.run(&["rev-parse", "HEAD"]);
    let error = slice(&f.dir, &commit, "scope", &roots(&["makepad-scope"]), &[]).unwrap_err();
    assert!(error.contains("scope/deps/vendored is a submodule"), "{error}");
    slice(&f.dir, &commit, "amp", &roots(&["makepad-amp"]), &[]).unwrap();
}

#[test]
fn lint_reports_references_outside_the_crate_that_its_include_does_not_cover() {
    let f = commercial("lint");
    let commit = f.commit();
    let findings = lint(&f.dir, &commit, &roots(&["makepad-amp"]), &[]).unwrap();
    let shown: Vec<String> = findings.iter().map(|x| format!("{}:{} {} {}", x.file, x.line, x.target, x.problem)).collect();
    assert_eq!(
        shown,
        vec![
            "stage/apps/amp/build.rs:1 stage/resources/build-only.txt outside the crate and not in its include",
            "stage/apps/amp/src/main.rs:2 stage/resources/secret.txt outside the crate and not in its include",
            "stage/apps/amp/src/main.rs:9 stage/resources/secret.txt outside the crate and not in its include",
            "stage/apps/amp/src/main.rs:11 scope names makepad-scope, which is not part of the slice",
            "stage/apps/amp/src/ui.splash:1 stage/app/resources/stage.svg outside the crate and not in its include",
        ],
        "covered: the included effects, a dependency's own file, the crate's own resources; Makepad's paths and comments are not references"
    );
    assert!(findings[1].reference.starts_with("include_str!("), "{}", findings[1]);
    assert!(lint(&f.dir, &commit, &roots(&["makepad-scope"]), &[]).unwrap().is_empty());
}

#[test]
fn lint_leaves_test_fixtures_alone() {
    let f = commercial("lint-fixtures");
    f.write("scope/tests/fixtures/syntax/shaped.rs", "include!(\"not_here.rs\");\n");
    let commit = f.commit();
    assert!(lint(&f.dir, &commit, &roots(&["makepad-scope"]), &[]).unwrap().is_empty());
}

#[test]
fn lint_skips_references_inside_string_literals_and_block_comments() {
    let f = commercial("lint-literals");
    f.write(
        "scope/src/fixture.rs",
        "#[test]\nfn t() {\n    let _ = r#\"\ninclude!(\"included.rs\");\n\"#;\n    let _ = \"include_str!(\\\"../x.txt\\\")\";\n    let _ = '\"';\n}\n/* include!(\"gone.rs\"); */\n",
    );
    let commit = f.commit();
    assert!(lint(&f.dir, &commit, &roots(&["makepad-scope"]), &[]).unwrap().is_empty());
}

#[test]
fn materialize_writes_the_slice_tree() {
    let f = commercial("materialize");
    let commit = f.commit();
    let slice = slice(&f.dir, &commit, "scope", &roots(&["makepad-scope"]), &[]).unwrap();
    let out = std::env::temp_dir().join(format!("source-slice-materialize-out-{}", std::process::id()));
    let _ = fs::remove_dir_all(&out);
    materialize(&f.dir, &slice.commit, &out).unwrap();
    assert!(out.join("scope/deps/scope_dep/src/lib.rs").is_file());
    assert!(out.join("src/lib.rs").is_file());
    assert!(!out.join("stage").exists() && !out.join("README.md").exists());
    assert_eq!(fs::read_to_string(out.join("Cargo.toml")).unwrap(), members_manifest(&slice.crates));
    assert!(materialize(&f.dir, &slice.commit, &out).unwrap_err().contains("not empty"));
    fs::remove_dir_all(&out).unwrap();
}

#[test]
fn paths_resolve_lexically_and_never_leave_the_repository() {
    assert_eq!(resolve("stage/apps/amp", "../../libs/x").as_deref(), Some("stage/libs/x"));
    assert_eq!(resolve("stage/apps/amp", "./src/../res").as_deref(), Some("stage/apps/amp/res"));
    assert_eq!(resolve("stage/apps/amp", "../../../").as_deref(), Some(""));
    assert_eq!(resolve("stage/apps/amp", "../../../../widgets"), None);
    assert_eq!(resolve("scope", "/abs/path"), None);
    assert!(under("stage/libs/x/y", "stage/libs/x") && under("a", "") && !under("stage/libsx", "stage/libs"));
}

/// A root's optional dependencies that its own features turn on are always
/// in the slice: a release may turn any of them on where it builds. One that
/// only its implicit feature reaches is in it when the slice's features turn
/// it on, with no default features, as the Runner builds it.
#[test]
fn a_roots_optional_dependencies_follow_the_slice_features() {
    let f = commercial("features");
    let commit = f.commit();
    let source = Source::load(&f.dir, &commit).unwrap();
    let closure = |features: &[&str]| -> Result<Vec<String>, String> {
        let features: Vec<String> = features.iter().map(|s| s.to_string()).collect();
        Ok(source.closure(&roots(&["makepad-scope"]), &features)?.iter().map(|c| c.name.clone()).collect())
    };
    // Without slice features, what Scope's own features turn on comes along:
    // `dep:x` (here a target table's, under the default feature `internal`)
    // and `x/f` (`via`); `x?/f` (`weak`) does not, nor does an implicit
    // feature no feature names (scope-extra). (Crates come in directory
    // order; scope-internal's own optional scope-rows comes along: a crate
    // that is not a root has all its optional dependencies followed.)
    let named = vec!["makepad-scope", "scope-internal", "scope-rows", "scope-dep", "scope-via"];
    assert_eq!(closure(&[]).unwrap(), named);
    assert_eq!(closure(&["internal"]).unwrap(), named);
    assert_eq!(closure(&["via"]).unwrap(), named);
    assert_eq!(closure(&["weak"]).unwrap(), named);
    // An implicit feature among the slice's features turns its dependency on.
    assert_eq!(closure(&["scope-extra"]).unwrap(), vec!["makepad-scope", "scope-extra", "scope-internal", "scope-rows", "scope-dep", "scope-via"]);
    assert_eq!(closure(&["all", "scope-weak"]).unwrap(), vec!["makepad-scope", "scope-internal", "scope-rows", "scope-dep", "scope-via", "scope-weak"]);
    // An optional dependency from elsewhere is a feature too.
    assert_eq!(closure(&["serde"]).unwrap(), named);
    // Named as `dep:` by a feature, a dependency has no implicit feature.
    assert!(closure(&["scope-internal"]).unwrap_err().contains("has the feature scope-internal"));
    assert!(closure(&["nope"]).unwrap_err().contains("No root package (makepad-scope) has the feature nope"));
    // With two roots a feature applies to the roots that have it.
    let both = source.closure(&roots(&["makepad-amp", "makepad-scope"]), &["internal".into()]).unwrap();
    assert!(both.iter().any(|c| c.name == "scope-internal") && both.iter().any(|c| c.name == "milkdrop"));

    // The slice follows: the crates the root's features name ship as source
    // (scope-internal, though `internal` is a default feature and the slice
    // has none) and are members; one left off is a placeholder package in
    // its directory (Cargo reads every path dependency's manifest), with its
    // name, version and feature names (implicit ones included), no
    // dependencies and an empty library, and not a member of the slice.
    let plain = slice(&f.dir, &commit, "scope", &roots(&["makepad-scope"]), &[]).unwrap();
    let files = f.files(&plain.commit);
    assert!(files.contains(&"scope/deps/internal/src/agents.rs".to_owned()) && files.contains(&"scope/deps/rows/src/lib.rs".to_owned()), "{files:?}");
    assert_eq!(f.show(&format!("{}:scope/deps/internal/Cargo.toml", plain.commit)), f.show(&format!("{commit}:scope/deps/internal/Cargo.toml")));
    assert!(f.show(&format!("{}:Cargo.toml", plain.commit)).contains("\"scope-internal\" = { path = \"scope/deps/internal\" }"));
    let extra_files: Vec<&String> = files.iter().filter(|file| file.starts_with("scope/deps/extra/")).collect();
    assert_eq!(extra_files, ["scope/deps/extra/Cargo.toml", "scope/deps/extra/src/lib.rs"]);
    let placeholder = f.show(&format!("{}:scope/deps/extra/Cargo.toml", plain.commit));
    assert_eq!(placeholder, placeholder_manifest(&source.crates["scope/deps/extra"]));
    assert!(placeholder.contains("name = \"scope-extra\"\nversion = \"0.1.0\"") && placeholder.contains("\n[features]\n\"default\" = []\n\"fast\" = []\n\"log\" = []\n"), "{placeholder}");
    assert!(!placeholder.contains("[dependencies]"), "{placeholder}");
    assert_eq!(f.show(&format!("{}:scope/deps/extra/src/lib.rs", plain.commit)), "");
    let doc = parse_toml(&placeholder).unwrap();
    assert_eq!(doc.get_path(&["package", "name"]).and_then(Toml::as_str), Some("scope-extra"));
    assert_eq!(plain.placeholders.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["scope-extra", "scope-weak"]);
    assert!(!f.show(&format!("{}:Cargo.toml", plain.commit)).contains("scope-extra"));
    let extra = slice(&f.dir, &commit, "scope", &roots(&["makepad-scope"]), &["scope-extra".into()]).unwrap();
    let files = f.files(&extra.commit);
    assert!(files.contains(&"scope/deps/extra/src/tables.rs".to_owned()), "{files:?}");
    assert_eq!(f.show(&format!("{}:scope/deps/extra/Cargo.toml", extra.commit)), f.show(&format!("{commit}:scope/deps/extra/Cargo.toml")));
    assert_eq!(extra.placeholders.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["scope-weak"]);
    assert!(f.show(&format!("{}:Cargo.toml", extra.commit)).contains("\"scope-extra\" = { path = \"scope/deps/extra\" }"));
}

/// A repository with a root workspace (Makepad's shape): the archive of a root reaching a
/// library through `{ workspace = true }` and a vendored crate through `[patch.crates-io]`.
#[test]
fn a_workspace_archive_holds_the_closure_and_a_workspace_that_builds_it() {
    let f = Fixture::new("workspace-archive");
    f.write(
        "Cargo.toml",
        "workspace.members = [\n    \"tools/run\",\n    \"libs/a\",\n    \"libs/other\",\n    \"libs/models/*\",\n]\nworkspace.exclude = [\"libs/vendored\"]\nworkspace.resolver = \"2\"\n\n[patch.crates-io]\nvendored = { path = \"libs/vendored\" }\nunused = { path = \"libs/other\" }\n\n[workspace.dependencies]\n# the workspace's crates\nlib-a = { path = \"libs/a\", version = \"0.1.0\" }\nlib-other = { path = \"libs/other\", version = \"0.1.0\" }\n\n[profile.release]\nincremental = false\n[profile.release.package.tool-run]\nopt-level = 3\n[profile.release.package.lib-other]\nopt-level = 3\n",
    );
    f.write("Cargo.lock", "# lock\n");
    f.write(
        "tools/run/Cargo.toml",
        &package("tool-run", "\n[package.metadata.commercial]\ninclude = [\"../../resources/font.ttf\"]\n\n[dependencies]\nlib-a = { workspace = true }\nvendored = \"1\"\nmodel = { path = \"../../libs/models/m\" }\n\n[dev-dependencies]\nlib-other = { workspace = true }\n\n[[test]]\nname = \"t\"\npath = \"tests/t.rs\"\n\n[target.'cfg(unix)'.dev-dependencies]\nlib-other = { workspace = true }\n"),
    );
    f.write("tools/run/src/main.rs", "fn main() {}\n");
    f.write("tools/run/tests/t.rs", "#[test] fn t() {}\n");
    f.write("tools/run/nested/Cargo.toml", &package("nested", ""));
    f.write("tools/run/nested/src/lib.rs", "");
    f.write("resources/font.ttf", "font");
    f.write("resources/other.ttf", "other");
    for (dir, name) in [("libs/a", "lib-a"), ("libs/other", "lib-other"), ("libs/vendored", "vendored"), ("libs/models/m", "model")] {
        f.write(&format!("{dir}/Cargo.toml"), &package(name, ""));
        f.write(&format!("{dir}/src/lib.rs"), "");
    }
    let commit = f.commit();
    let archive = workspace_archive(&f.dir, &commit, &roots(&["tool-run"]), "tool", "tool-1").unwrap();
    let dirs: Vec<&str> = archive.slice.crates.iter().map(|(_, d)| d.as_str()).collect();
    assert_eq!(dirs, ["libs/a", "libs/models/m", "libs/vendored", "tools/run"]);

    let mut cursor = std::io::Cursor::new(archive.zip.clone());
    let directory = makepad_zip_file::zip_read_central_directory(&mut cursor).unwrap();
    let mut files = std::collections::BTreeMap::new();
    for header in &directory.file_headers {
        let data = header.extract(&mut cursor).unwrap();
        files.insert(header.file_name.clone(), String::from_utf8(data).unwrap());
    }
    let names: Vec<&str> = files.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "tool-1/Cargo.lock",
            "tool-1/Cargo.toml",
            "tool-1/SOURCE_COMMITS",
            "tool-1/libs/a/Cargo.toml",
            "tool-1/libs/a/src/lib.rs",
            "tool-1/libs/models/m/Cargo.toml",
            "tool-1/libs/models/m/src/lib.rs",
            "tool-1/libs/other/Cargo.toml",
            "tool-1/libs/other/src/lib.rs",
            "tool-1/libs/vendored/Cargo.toml",
            "tool-1/libs/vendored/src/lib.rs",
            "tool-1/resources/font.ttf",
            "tool-1/tools/run/Cargo.toml",
            "tool-1/tools/run/src/main.rs",
            "tool-1/tools/run/tests/t.rs",
        ]
    );
    assert_eq!(files["tool-1/SOURCE_COMMITS"], format!("{commit}\n"));
    let manifest = &files["tool-1/Cargo.toml"];
    // members: listed or not excluded; the excluded vendored crate stays out of the workspace
    assert!(manifest.contains("members = [\n    \"libs/a\",\n    \"libs/models/m\",\n    \"tools/run\",\n]\nexclude = [\n    \"libs/vendored\",\n]\n"), "{manifest}");
    assert!(manifest.contains("resolver = \"2\""), "{manifest}");
    assert!(manifest.contains("lib-a = { path = \"libs/a\"") && !manifest.contains("lib-other"), "{manifest}");
    assert!(manifest.contains("vendored = { path = \"libs/vendored\" }") && !manifest.contains("unused ="), "{manifest}");
    assert!(manifest.contains("[profile.release]\nincremental = false\n") && manifest.contains("[profile.release.package.tool-run]\nopt-level = 3\n"), "{manifest}");
    assert!(!manifest.contains("workspace.members") && !manifest.contains("# the workspace's crates"), "{manifest}");
    // the member's manifest is as written; its dev-dependency outside the slice is a placeholder
    assert_eq!(files["tool-1/tools/run/Cargo.toml"], f.show(&format!("{commit}:tools/run/Cargo.toml")));
    assert!(files["tool-1/libs/other/Cargo.toml"].contains("not part of this slice") && files["tool-1/libs/other/src/lib.rs"].is_empty());
    // the same commit and roots give the same bytes
    assert_eq!(workspace_archive(&f.dir, &commit, &roots(&["tool-run"]), "tool", "tool-1").unwrap().zip, archive.zip);
    // a repository without a root workspace has no archive of this kind
    let c = commercial("archive-no-workspace");
    let head = c.commit();
    assert!(workspace_archive(&c.dir, &head, &roots(&["makepad-amp"]), "amp", "amp").is_err());
}

/// The commercial repository cloned into this checkout (`apps/commercial`) as its working tree
/// stands: a commit of its tracked files, written through a copy of its index so the checkout's
/// own index, branch and files are untouched. `None` where it is not cloned: nothing to slice.
fn commercial_checkout(name: &str) -> Option<(PathBuf, Source, String)> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../apps/commercial");
    let slices = fs::read_to_string(repo.join("slices.json")).ok();
    let index = git(&repo, &["rev-parse", "--path-format=absolute", "--git-path", "index"], None, &[]);
    let (Some(slices), Ok(real)) = (slices, index) else {
        eprintln!("{name}: no commercial repository checked out at {}: nothing sliced", repo.display());
        return None;
    };
    let real = PathBuf::from(text(real).unwrap());
    let index = std::env::temp_dir().join(format!("source-slice-{name}-index-{}", std::process::id()));
    fs::copy(&real, &index).unwrap();
    let env = [ENV, &[("GIT_INDEX_FILE", index.to_str().unwrap())]].concat();
    git(&repo, &["add", "-u"], None, &env).unwrap();
    let tree = text(git(&repo, &["write-tree"], None, &env).unwrap()).unwrap();
    let commit = text(git(&repo, &["commit-tree", "--no-gpg-sign", "-m", "working tree", &tree], None, &env).unwrap()).unwrap();
    fs::remove_file(&index).unwrap();
    let source = Source::load(&repo, &commit).unwrap();
    Some((repo, source, slices))
}

/// The root packages `slices.json` gives `app`.
fn slice_roots(slices: &str, app: &str) -> Vec<String> {
    let rest = slices.split_once(&format!("\"{app}\"")).unwrap_or_else(|| panic!("slices.json has no {app}")).1;
    let list = rest.split_once('[').unwrap().1.split_once(']').unwrap().0;
    list.split('"').skip(1).step_by(2).map(str::to_owned).collect()
}

fn slice_files(repo: &Path, commit: &str) -> Vec<String> {
    text(git(repo, &["ls-tree", "-r", "--name-only", commit], None, &[]).unwrap()).unwrap().lines().map(str::to_owned).collect()
}

/// Town's licensed slice is its crates under `town/` and the web files its core embeds: nothing
/// of another commercial product ships with it, and nothing it references is left behind.
#[test]
fn town_slice_closure_is_strictly_town_and_web() {
    let Some((repo, source, slices)) = commercial_checkout("town") else { return };
    let roots = slice_roots(&slices, "town");
    assert_eq!(roots, ["makepad-town"]);
    let slice = source.slice(&repo, "town", &roots, &[]).unwrap();
    assert_eq!(
        slice.crates,
        [
            ("makepad-town".to_owned(), "town/app".to_owned()),
            ("makepad-town-core".to_owned(), "town/core".to_owned()),
            ("makepad-town-ui".to_owned(), "town/ui".to_owned()),
            ("makepad-town-wasm-pack".to_owned(), "town/wasm_pack".to_owned()),
        ]
    );
    let files = slice_files(&repo, &slice.commit);
    let own = ["town/app/", "town/core/", "town/ui/", "town/wasm_pack/", "town/web/"];
    for dir in own {
        assert!(files.iter().any(|f| f.starts_with(dir)), "the slice has nothing of {dir}");
    }
    for other in ["scope/", "stage/", "sandbox/", "runner/", "intake/", "engine/", "libs/effects/"] {
        let leaked: Vec<&String> = files.iter().filter(|f| f.starts_with(other)).collect();
        assert!(leaked.is_empty(), "files of {other} in Town's slice: {leaked:?}");
    }
    let outside: Vec<&String> = files.iter().filter(|f| !own.iter().any(|dir| f.starts_with(dir)) && *f != "Cargo.toml" && *f != "src/lib.rs").collect();
    assert!(outside.is_empty(), "besides the generated members package, only Town's crates and web files ship: {outside:?}");
    let findings = source.lint(&repo, &roots, &[]).unwrap();
    assert!(findings.is_empty(), "references the slice does not ship:\n{}", findings.iter().map(|f| f.to_string()).collect::<Vec<_>>().join("\n"));
}

/// No other product's slice carries a file of Town: Scope's has none under `town/`.
#[test]
fn scope_slice_never_includes_town() {
    let Some((repo, source, slices)) = commercial_checkout("scope") else { return };
    let roots = slice_roots(&slices, "scope");
    assert_eq!(roots, ["makepad-scope"]);
    let slice = source.slice(&repo, "scope", &roots, &[]).unwrap();
    assert!(slice.crates.iter().chain(&slice.placeholders).all(|(name, dir)| !name.contains("town") && !under(dir, "town")), "{:?}", slice.crates);
    let files = slice_files(&repo, &slice.commit);
    assert!(files.iter().any(|f| f.starts_with("scope/")), "Scope's own files are there");
    let town: Vec<&String> = files.iter().filter(|f| f.starts_with("town/")).collect();
    assert!(town.is_empty(), "files of Town in Scope's slice: {town:?}");
}
