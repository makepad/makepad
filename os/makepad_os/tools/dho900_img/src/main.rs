//! Build offline boot images and exchange RAM-only OTA frames.

use dho900_img::sha1::hex;
use dho900_img::{bootimg, image, rsce, store_img, Result};
use std::path::Path;

const USAGE: &str = "dho900-img image <kernel ELF or Image> <out Image>      flatten and check the kernel
dho900-img ota ping|console|pstore|reboot <ip[:port]> [--key <64-hex>]
dho900-img ota kexec <ip[:port]> <Image> [--dry-run] [--key <64-hex>]
dho900-img ota put <ip[:port]> <store-key> <local-file> [--key <64-hex>]
dho900-img ota start-jit <ip[:port]> [store-key] [--key <64-hex>]
dho900-img ota stage <ip[:port]> <A|B> <Image> [--tries 1..5] [--key <64-hex>]
dho900-img ota commit <ip[:port]> [--key <64-hex>]
  --key overrides MAKEPAD_OTA_KEY. Only ping and dry-run kexec accept unsigned requests.
dho900-img patch-dtb <in> <out> --append|--set-bootargs <args>
dho900-img check-image <Image>                            check an arm64 Image header
dho900-img rsce <device tree> <out>                       an RSCE with rk-kernel.dtb
dho900-img rsce-list <rsce>                               the entries of an RSCE
dho900-img store <out> <MiB> [--std DIR] [--drivers DIR]  a makepad-store RAM disk
dho900-img boot <out> --kernel F --dtb F [--ramdisk F] [--name N]
                                                          the recovery boot image
dho900-img inspect <boot image>                           header, sections, id check
dho900-img verify <boot image>                            every check the loader makes
dho900-img unpack <boot image> <dir>                      kernel, ramdisk, second, rk-kernel.dtb";

fn read(path: &str) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|e| format!("{path}: {e}"))
}

fn write(path: &str, bytes: &[u8]) -> Result<()> {
    std::fs::write(path, bytes).map_err(|e| format!("{path}: {e}"))
}

/// `--name value` options after the positional arguments.
fn option<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(String::as_str)
}

fn print_image(info: &image::ImageInfo) {
    println!(
        "arm64 Image: {} bytes, image_size {:#x}, flags {:#x}, text_offset 0, entered at {:#x}, ends at {:#x} (limit {:#x})",
        info.file_len,
        info.header.image_size,
        info.header.flags,
        image::KERNEL_ADDR,
        image::KERNEL_ADDR + info.ram_len,
        image::KERNEL_LIMIT
    );
}

fn print_boot(info: &bootimg::BootInfo) {
    println!("boot image v{}: page {}, {} bytes, name {:?}", info.header_version, info.page_size, info.total_len, info.name);
    println!("  kernel  {:>9} bytes at {:#010x}", info.kernel_size, info.kernel_addr);
    println!("  ramdisk {:>9} bytes at {:#010x}", info.ramdisk_size, info.ramdisk_addr);
    println!("  second  {:>9} bytes at {:#010x}", info.second_size, info.second_addr);
    println!("  id      {} ({})", hex(&info.id[..20]), if info.id_ok() { "matches" } else { "DOES NOT MATCH" });
}

fn run(args: &[String]) -> Result<()> {
    let arg = |i: usize| args.get(i).map(String::as_str).ok_or_else(|| USAGE.to_string());
    match arg(0)? {
        "ota" => dho900_img::ota::run(&args[1..], &mut std::io::stdout().lock())?,
        "patch-dtb" if args.len() == 5 => {
            let append = match arg(3)? {
                "--append" => true,
                "--set-bootargs" => false,
                _ => return Err(USAGE.to_string()),
            };
            write(arg(2)?, &dho900_img::patch_dtb::patch(&read(arg(1)?)?, arg(4)?, append)?)?;
        }
        "image" => {
            let img = image::load_kernel(read(arg(1)?)?)?;
            let info = image::verify_image(&img)?;
            write(arg(2)?, &img)?;
            print_image(&info);
        }
        "check-image" => print_image(&image::verify_image(&read(arg(1)?)?)?),
        "rsce" => {
            let out = rsce::build_dtb(&read(arg(1)?)?)?;
            write(arg(2)?, &out)?;
            println!("RSCE: {} bytes, {}", out.len(), rsce::DTB_ENTRY);
        }
        "rsce-list" => {
            for e in rsce::parse(&read(arg(1)?)?)? {
                println!("{:<32} {:>9} bytes", e.name, e.data.len());
            }
        }
        "store" => {
            let mib: u64 = arg(2)?.parse().map_err(|_| "MiB: a whole number".to_string())?;
            let std = match option(args, "--std") {
                Some(dir) => store_img::collect_tree(Path::new(dir), &|_| true)?,
                None => Vec::new(),
            };
            let drivers = match option(args, "--drivers") {
                Some(dir) => store_img::collect_tree(Path::new(dir), &store_img::is_driver_source)?,
                None => Vec::new(),
            };
            let (bytes, s) = store_img::build(mib * 256, &std, &drivers)?;
            write(arg(1)?, &bytes)?;
            println!("makepad-store: {} blocks, std bundle {} files ({} bytes), {} driver keys", s.blocks, s.std_files, s.std_bytes, s.driver_keys);
        }
        "boot" => {
            let kernel = image::load_kernel(read(option(args, "--kernel").ok_or("--kernel is required")?)?)?;
            let dtb = read(option(args, "--dtb").ok_or("--dtb is required")?)?;
            let ramdisk = option(args, "--ramdisk").map(read).transpose()?.unwrap_or_default();
            let parts = bootimg::BootParts { kernel, ramdisk, second: rsce::build_dtb(&dtb)?, name: option(args, "--name").unwrap_or("makepados").to_string(), cmdline: String::new() };
            let img = bootimg::build(&parts)?;
            let info = bootimg::verify(&img)?;
            write(arg(1)?, &img)?;
            print_boot(&info);
        }
        "inspect" => {
            let bytes = read(arg(1)?)?;
            let info = bootimg::inspect(&bytes)?;
            print_boot(&info);
            let parts = bootimg::unpack(&bytes)?;
            match image::verify_image(&parts.kernel) {
                Ok(i) => print_image(&i),
                Err(e) => println!("  kernel: {e}"),
            }
            match rsce::parse(&parts.second) {
                Ok(entries) => entries.iter().for_each(|e| println!("  RSCE {} ({} bytes)", e.name, e.data.len())),
                Err(e) => println!("  second: {e}"),
            }
        }
        "verify" => {
            let info = bootimg::verify(&read(arg(1)?)?)?;
            print_boot(&info);
            println!("ok: the stock loader's checks pass");
        }
        "unpack" => {
            let parts = bootimg::unpack(&read(arg(1)?)?)?;
            let dir = Path::new(arg(2)?);
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
            write(&path("kernel"), &parts.kernel)?;
            write(&path("ramdisk"), &parts.ramdisk)?;
            write(&path("second"), &parts.second)?;
            if let Ok(entries) = rsce::parse(&parts.second) {
                if let Some(e) = entries.iter().find(|e| e.name == rsce::DTB_ENTRY) {
                    write(&path(rsce::DTB_ENTRY), &e.data)?;
                }
            }
            println!("unpacked into {}", dir.display());
        }
        _ => return Err(USAGE.to_string()),
    }
    Ok(())
}

fn main() {
    let args: Result<Vec<String>> = std::env::args_os().skip(1)
        .map(|s| s.into_string().map_err(|_| "command-line arguments must be UTF-8".to_string()))
        .collect();
    if let Err(e) = args.and_then(|args| run(&args)) {
        eprintln!("dho900-img: {e}");
        std::process::exit(1);
    }
}
