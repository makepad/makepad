//! Inspect a GB20x GSP ELF and optionally its GB202 570.144 companion files.
//! Inputs are uncompressed files, pipes or stdin. No device I/O.
#![forbid(unsafe_code)]

use makepad_os_nv::gsp_boot::{gb202, inspect_fw_elf};
use makepad_os_nv::regs::FirmwareAbiKind;
use std::ffi::OsStr;
use std::io::{self, Read};
use std::process::ExitCode;

fn read_input(path: &OsStr) -> io::Result<Vec<u8>> {
    if path == "-" {
        let mut bytes = Vec::new();
        io::stdin().lock().read_to_end(&mut bytes)?;
        return Ok(bytes);
    }
    let kind = std::fs::metadata(path)?.file_type();
    #[cfg(unix)]
    if std::os::unix::fs::FileTypeExt::is_fifo(&kind) {
        return std::fs::read(path);
    }
    if !kind.is_file() {
        return Err(io::Error::other("expected a regular file or pipe"));
    }
    std::fs::read(path)
}

fn inspect() -> Result<(), String> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if !matches!(args.len(), 1 | 3) || args.iter().filter(|s| *s == "-").count() > 1 {
        return Err("usage: inspect_gsp <gsp> [<fmc> <bootloader>] (uncompressed files or pipes, '-' for stdin once)".into());
    }
    let data = read_input(&args[0]).map_err(|e| format!("GSP: {e}"))?;
    let info = inspect_fw_elf(&data).map_err(|e| e.to_string())?;
    // Print typed metadata only. An unknown version section may contain arbitrary text.
    let version = match info.abi {
        FirmwareAbiKind::SignedRelease { major, minor, patch } => format!("{major}.{minor}.{patch:02}"),
        FirmwareAbiKind::MockBlackwell => "synthetic".into(),
        FirmwareAbiKind::SignedUnknown => "unknown".into(),
    };
    if let [_, fmc_path, loader_path] = &args[..] {
        if !matches!(info.abi, FirmwareAbiKind::SignedRelease { major: 570, minor: 144, patch: 0 }) {
            return Err("GB202 companion inspection requires GSP release 570.144".into());
        }
        let fmc_bytes = read_input(fmc_path).map_err(|e| format!("FMC: {e}"))?;
        let fmc = gb202::parse_fmc(&fmc_bytes).map_err(|e| e.to_string())?;
        let loader_bytes = read_input(loader_path).map_err(|e| format!("bootloader: {e}"))?;
        let loader = gb202::parse_bootloader(&loader_bytes).map_err(|e| e.to_string())?;
        println!("gsp_bytes={} fmc_bytes={} bootloader_bytes={}", data.len(), fmc_bytes.len(), loader_bytes.len());
        println!("fmc_image_bytes={} hash_bytes={} fmc_signature_bytes={} public_key_bytes={} section_crcs=ok",
            fmc.image.len(), fmc.hash.len(), fmc.signature.len(), fmc.public_key.len());
        println!("bootloader_image_bytes={} manifest_bytes={} monitor_data_bytes={} monitor_code_bytes={} tail_bytes={}",
            loader.image.len(), loader.manifest.len(), loader.monitor_data.len(), loader.monitor_code.len(), loader.tail.len());
    }
    println!("version={version} sections={} image_bytes={} image_crc32={:#010x}",
        info.section_count, info.image_bytes, info.image_crc32);
    println!("signature_section={} signature_bytes={} bare_metal_supported={}",
        info.signature_section, info.signature_bytes, info.bare_metal_supported);
    Ok(())
}

fn main() -> ExitCode {
    match inspect() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
