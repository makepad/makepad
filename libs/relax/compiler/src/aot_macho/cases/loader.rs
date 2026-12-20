//! Exercise the launcher's actual confirmed-loader selection without starting an app.
use std::path::Path;

fn main() {
    let home = std::env::args().nth(1).unwrap();
    let loader = makepad_loader_switch::confirmed(&Path::new(&home).join("cache/loader"));
    println!("{}", loader.binary.display());
}
