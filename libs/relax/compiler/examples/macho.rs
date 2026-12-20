//! cargo run -p relax-compiler --example macho -- main.rs output [dependency=lib.rs ...]
#![forbid(unsafe_code)]

fn main() -> Result<(), String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [source, path, deps @ ..] = args.as_slice() else {
        return Err("expected source.rs output [dependency=lib.rs ...]".into());
    };
    let deps = deps.iter().map(|d| d.split_once('=').ok_or("expected dependency=lib.rs"))
        .collect::<Result<Vec<_>, _>>()?;
    let image = relax_compiler::aot_macho::compile(source, &deps)?;
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o755);
    }
    use std::io::Write;
    let mut out = options.write(true).create_new(true).open(path).map_err(|e| e.to_string())?;
    out.write_all(&image.bytes).map_err(|e| e.to_string())?;
    println!("{} bytes, {} functions, {} code, {} constants, {} data, {} rebases, imports {:?}",
        image.bytes.len(), image.functions, image.code_bytes, image.constants, image.data, image.rebases, image.imports);
    Ok(())
}
