#![forbid(unsafe_code)]

use makepad_os_vm_img::{build, verify, Build};
use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

const USAGE: &str = "vm-img build --arch x86_64|aarch64 --kernel FILE --rootfs DIR --init FILE --out DIR
             [--cargo-cache DIR] [--initrd FILE] [--target-mib N]
vm-img verify --dir DIR";

fn run() -> Result<(), String> {
    let mut args = std::env::args_os().skip(1);
    let command = args.next().and_then(|s| s.into_string().ok()).ok_or(USAGE)?;
    if matches!(command.as_str(), "--help" | "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    let mut flags = BTreeMap::new();
    while let Some(flag) = args.next() {
        let flag = flag.into_string().map_err(|_| USAGE)?;
        let value = args.next().filter(|v| !v.is_empty()).ok_or_else(|| format!("missing value for {flag}"))?;
        if flags.insert(flag.clone(), value).is_some() { return Err(format!("duplicate option {flag}")); }
    }
    let mut take = |key: &str| flags.remove(key).ok_or_else(|| format!("missing option {key}"));
    let (dir, spec) = match command.as_str() {
        "build" => {
            let arch = take("--arch")?.into_string().map_err(|_| USAGE)?.parse()?;
            let kernel = take("--kernel")?.into();
            let rootfs = take("--rootfs")?.into();
            let init = take("--init")?.into();
            let out = PathBuf::from(take("--out")?);
            let target_mib = flags.remove("--target-mib").unwrap_or_else(|| OsString::from("1024"))
                .to_str().and_then(|s| s.parse().ok()).ok_or("invalid --target-mib")?;
            let spec = Build { arch, kernel, rootfs, init, target_mib,
                cargo_cache: flags.remove("--cargo-cache").map(Into::into),
                initrd: flags.remove("--initrd").map(Into::into) };
            (out, Some(spec))
        }
        "verify" => (PathBuf::from(take("--dir")?), None),
        _ => return Err(USAGE.into()),
    };
    if let Some(flag) = flags.keys().next() { return Err(format!("unknown option {flag}")); }
    let files = match spec {
        Some(spec) => build(&spec, &dir),
        None => verify(&dir),
    }.map_err(|e| e.to_string())?;
    println!("verified {}", files.join(" "));
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vm-img: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
