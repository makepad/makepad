// The launcher replaces itself. Keep the PID out of the byte-for-byte output comparison.
fn main() {
    std::fs::write("pid", std::process::id().to_string()).unwrap();
    for arg in std::env::args() {
        println!("{arg}");
    }
    for key in ["PROBE", "RELAX_HOME", "RELAX_LOADER"] {
        println!("{}", std::env::var(key).unwrap_or_default());
    }
    eprintln!("probe");
    std::process::exit(42);
}
