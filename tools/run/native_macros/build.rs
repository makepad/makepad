//! Makepad's set (relax-native-macros gen.rs): the script and widget derives and their libraries.
//! `dir` is relative to this manifest's folder.
#[path = "../../../libs/relax/native_macros/gen.rs"]
mod gen;
#[path = "../../../libs/relax/base/src/sha256.rs"]
#[allow(dead_code)]
mod sha256;
#[path = "../../../libs/relax/self_stamp.rs"]
mod self_stamp;
#[path = "../../../libs/relax/base/src/toml/parser.rs"]
#[allow(dead_code)]
mod toml;

use gen::Row;
use self_stamp::vfs;
use std::path::PathBuf;

const ROWS: &[Row] = &[
    Row { name: "makepad_script_derive", dir: "../../../platform/script/derive", module: Some("script"), features: &[] },
    Row { name: "makepad_script_derive_impl", dir: "../../../platform/script/derive_impl", module: None, features: &[] },
    // the wrapper's `default` and `nightly` features are unused markers; makepad_live_id (the base
    // set's) is an unused dependency of it, kept for the graph's validation and not linked here
    Row { name: "makepad_derive_widget", dir: "../../../widgets/derive_widget", module: Some("widget"), features: &["default", "nightly"] },
    Row { name: "makepad_derive_widget_impl", dir: "../../../widgets/derive_widget_impl", module: None, features: &[] },
];

fn main() {
    let dir = |name| PathBuf::from(std::env::var_os(name).unwrap());
    let set = gen::generate(&dir("CARGO_MANIFEST_DIR"), ROWS).unwrap_or_else(|e| panic!("{e}"));
    for (name, text) in &set.files {
        std::fs::write(dir("OUT_DIR").join(name), text).expect("write native macro set");
    }
    self_stamp::write(&set.stamped);
    println!("{}", set.lines.join("\n"));
}
