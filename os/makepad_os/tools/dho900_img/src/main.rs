#![forbid(unsafe_code)]

//! Build offline boot images and exchange RAM-only OTA frames.

use dho900_img::sha1::hex;
use dho900_img::{adb_tcp, bootimg, image, install, recovery, rsce, sd_make, store_img, usb_make, Result};
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::{Path, PathBuf},
    time::Duration,
};

const USAGE: &str = "dho900-img image <kernel ELF or Image> <out Image>      flatten and check the kernel
dho900-img ota ping|console|pstore|reboot <ip[:port]> [--key <64-hex>]
dho900-img ota kexec <ip[:port]> <Image> [--dry-run] [--key <64-hex>]
dho900-img ota put <ip[:port]> <store-key> <local-file> [--key <64-hex>]
dho900-img ota start-jit <ip[:port]> [store-key] [--key <64-hex>]
dho900-img ota stage <ip[:port]> <A|B> <Image> [--tries 1..5] [--key <64-hex>]
dho900-img ota commit <ip[:port]> [--key <64-hex>]
  --key overrides MAKEPAD_OTA_KEY. Only ping and dry-run kexec accept unsigned requests.
dho900-img usb-make --out IMAGE --jit-elf FILE --std-bundle FILE|DIR --git-pack FILE
                    [--size-mib 2048] [--commercial-pack FILE|--commercial-git-pack FILE]
                    [--kernel IMAGE|ELF] [--compress-jit|--no-compress-jit] [--ota-key HEX]
dho900-img build-recovery --out IMAGE --stage1 IMAGE|ELF --factory-stage2 IMAGE|ELF --dtb FILE
                          [--ip CIDR] [--gw IP] [--mac MAC] [--ota-key HEX]
dho900-img backup --ip IP [--port 55555] --dir DIR [--include-rigol]
dho900-img install --ip IP [--port 55555] --recovery IMAGE --backup-dir DIR
                   [--max-strikes 3] [--internal-store-mib 0] [--dry-run]
dho900-img uninstall --ip IP [--port 55555] [--restore-recovery FILE] [--remove-internal-store]
dho900-img sd-make --out IMAGE --stock-backup-dir DIR --recovery IMAGE --store-img FILE [--makepad-mib 2048]
dho900-img patch-dtb <in> <out> --append|--set-bootargs <args>
dho900-img check-image <Image>                            check an arm64 Image header
dho900-img rsce <device tree> <out>                       an RSCE with rk-kernel.dtb
dho900-img rsce-list <rsce>                               the entries of an RSCE
dho900-img store <out> <MiB> [--std DIR] [--drivers DIR] [--git-pack EXT] [--commercial-git-pack EXT]
                             [--compress-jit] [--put KEY=FILE] [--tree PREFIX=DIR]
dho900-img std-bundle <dir> <out>                         encode the standard library bundle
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

/// Strict option parsing for image builders: catch spelling mistakes before creating output.
struct Flags<'a>(std::collections::BTreeMap<&'a str, &'a str>);

impl<'a> Flags<'a> {
    fn parse(args: &'a [String], values: &[&str], switches: &[&str]) -> Result<Self> {
        let mut flags = std::collections::BTreeMap::new();
        let mut iter = args.iter().map(String::as_str);
        while let Some(flag) = iter.next() {
            let value = if switches.contains(&flag) {
                ""
            } else if values.contains(&flag) {
                iter.next().filter(|v| !v.starts_with("--")).ok_or_else(|| format!("{flag} requires a value"))?
            } else {
                return Err(format!("unknown option {flag}"));
            };
            if flags.insert(flag, value).is_some() {
                return Err(format!("duplicate option {flag}"));
            }
        }
        Ok(Self(flags))
    }
    fn get(&self, key: &str) -> Option<&'a str> {
        self.0.get(key).copied()
    }
    fn require(&self, key: &str) -> Result<&'a str> {
        self.get(key).ok_or_else(|| format!("{key} is required"))
    }
    fn mib(&self, key: &str, min: u64) -> Result<u64> {
        self.get(key)
            .unwrap_or("2048")
            .parse::<u64>()
            .ok()
            .filter(|&n| n >= min)
            .ok_or_else(|| format!("{key} must be a whole number of at least {min} MiB"))
    }
}

fn adb_addr(ip: &str, port: Option<&str>) -> Result<SocketAddr> {
    let port: u16 = port
        .unwrap_or("55555")
        .parse()
        .map_err(|_| "--port must be a valid TCP port (default 55555)".to_string())?;
    let ip: Ipv4Addr = ip.parse().map_err(|_| format!("invalid IPv4 address {ip:?}"))?;
    Ok(SocketAddr::V4(SocketAddrV4::new(ip, port)))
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
        "usb-make" => {
            let f = Flags::parse(
                &args[1..],
                &[
                    "--out",
                    "--size-mib",
                    "--jit-elf",
                    "--std-bundle",
                    "--git-pack",
                    "--commercial-pack",
                    "--commercial-git-pack",
                    "--kernel",
                    "--ota-key",
                ],
                &["--compress-jit", "--no-compress-jit"],
            )?;
            if f.get("--compress-jit").is_some() && f.get("--no-compress-jit").is_some() {
                return Err("select one JIT compression mode".into());
            }
            if f.get("--commercial-pack").is_some() && f.get("--commercial-git-pack").is_some() {
                return Err("supply the commercial pack once".into());
            }
            let out = Path::new(f.require("--out")?);
            usb_make::build(
                out,
                usb_make::UsbInputs {
                    store_mib: f.mib("--size-mib", 512)?,
                    jit_elf: read(f.require("--jit-elf")?)?,
                    std_bundle: store_img::read_std_bundle(Path::new(f.require("--std-bundle")?))?,
                    git_pack: read(f.require("--git-pack")?)?,
                    commercial_pack: f
                        .get("--commercial-pack")
                        .or(f.get("--commercial-git-pack"))
                        .map(read)
                        .transpose()?,
                    kernel: f.get("--kernel").map(read).transpose()?,
                    ota_key: f.get("--ota-key").map(str::to_owned),
                    compress_jit: f.get("--no-compress-jit").is_none(),
                },
            )?;
            println!("Wrote USB image {}", out.display());
        }
        "build-recovery" => {
            let f = Flags::parse(
                &args[1..],
                &["--out", "--stage1", "--factory-stage2", "--dtb", "--ip", "--gw", "--mac", "--ota-key"],
                &[],
            )?;
            let out = f.require("--out")?;
            let img = recovery::build(
                read(f.require("--stage1")?)?,
                read(f.require("--factory-stage2")?)?,
                &read(f.require("--dtb")?)?,
                recovery::NetworkOptions {
                    ip: f.get("--ip"),
                    gw: f.get("--gw"),
                    mac: f.get("--mac"),
                    ota_key: f.get("--ota-key"),
                },
            )?;
            write(out, &img)?;
            println!("Wrote verified recovery image {out} ({} bytes)", img.len());
        }
        "backup" => {
            let f = Flags::parse(&args[1..], &["--ip", "--port", "--dir"], &["--include-rigol"])?;
            let addr = adb_addr(f.require("--ip")?, f.get("--port"))?;
            let dir = Path::new(f.require("--dir")?);
            let mut adb = adb_tcp::AdbClient::connect(addr, Duration::from_secs(30)).map_err(|e| e.to_string())?;
            let manifest = install::run_backup(&mut adb, dir, f.get("--include-rigol").is_some())
                .map_err(|e| e.to_string())?;
            println!("Backed up {} partitions to {} (manifest.sha256 verified)", manifest.len(), dir.display());
        }
        "install" => {
            let f = Flags::parse(
                &args[1..],
                &["--ip", "--port", "--recovery", "--backup-dir", "--max-strikes", "--internal-store-mib"],
                &["--dry-run"],
            )?;
            let addr = adb_addr(f.require("--ip")?, f.get("--port"))?;
            let max_strikes: u8 = f
                .get("--max-strikes")
                .unwrap_or("3")
                .parse()
                .map_err(|_| "--max-strikes must be an integer 2..=5".to_string())?;
            if !(2..=5).contains(&max_strikes) {
                return Err("--max-strikes must be in 2..=5".into());
            }
            let internal_store_mib: u32 = f
                .get("--internal-store-mib")
                .unwrap_or("0")
                .parse()
                .map_err(|_| "--internal-store-mib must be 0 or >= 1024".to_string())?;
            if internal_store_mib != 0 && internal_store_mib < 1024 {
                return Err("--internal-store-mib must be 0 or >= 1024".into());
            }
            let plan = install::InstallPlan {
                recovery_img: read(f.require("--recovery")?)?,
                backup_dir: PathBuf::from(f.require("--backup-dir")?),
                max_strikes,
                internal_store_mib,
                dry_run: f.get("--dry-run").is_some(),
            };
            let mut adb = adb_tcp::AdbClient::connect(addr, Duration::from_secs(60)).map_err(|e| e.to_string())?;
            let summary = install::run_install(&mut adb, &plan).map_err(|e| e.to_string())?;
            if summary.dry_run {
                println!(
                    "Dry-run OK: verified PARM, backup KRNL interlock, and recovery SHA-256 {} (zero bytes written; backup in {})",
                    summary.recovery_sha256,
                    summary.backup_dir.display()
                );
            } else {
                println!(
                    "Installed Zero-OOS MakepadOS (recovery SHA-256 {}, boot flipped={}, backup in {})",
                    summary.recovery_sha256,
                    summary.boot_flipped,
                    summary.backup_dir.display()
                );
            }
        }
        "uninstall" => {
            let f = Flags::parse(
                &args[1..],
                &["--ip", "--port", "--restore-recovery"],
                &["--remove-internal-store"],
            )?;
            let addr = adb_addr(f.require("--ip")?, f.get("--port"))?;
            let restore_recovery = f.get("--restore-recovery").map(read).transpose()?;
            let mut adb = adb_tcp::AdbClient::connect(addr, Duration::from_secs(60)).map_err(|e| e.to_string())?;
            install::run_uninstall(&mut adb, restore_recovery.as_deref(), f.get("--remove-internal-store").is_some())
                .map_err(|e| e.to_string())?;
            println!("Uninstalled MakepadOS: restored stock KRNL boot selector and reset misc strike records");
        }
        "sd-make" => {
            let f = Flags::parse(
                &args[1..],
                &["--out", "--stock-backup-dir", "--recovery", "--store-img", "--makepad-mib"],
                &[],
            )?;
            let out = Path::new(f.require("--out")?);
            sd_make::build(
                Path::new(f.require("--stock-backup-dir")?),
                Path::new(f.require("--recovery")?),
                Path::new(f.require("--store-img")?),
                f.mib("--makepad-mib", 2048)?,
                out,
            )?;
            println!("Wrote replacement SD image {}", out.display());
        }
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
            let mut std = Vec::new();
            let mut drivers = Vec::new();
            let mut git_pack = None;
            let mut commercial_git_pack = None;
            let mut extra_kv: Vec<(String, Vec<u8>)> = Vec::new();
            let mut compress_jit = false;
            let mut opts = args[3..].iter();
            while let Some(flag) = opts.next() {
                let flag = flag.as_str();
                if flag == "--compress-jit" {
                    compress_jit = true;
                    continue;
                }
                let value = opts.next().ok_or_else(|| format!("{flag} requires a value"))?;
                match flag {
                    "--std" => std = store_img::collect_tree(Path::new(value), &|_| true)?,
                    "--drivers" => drivers = store_img::collect_tree(Path::new(value), &store_img::is_driver_source)?,
                    "--git-pack" => git_pack = Some(read(value)?),
                    "--commercial-git-pack" => commercial_git_pack = Some(read(value)?),
                    "--put" => {
                        let (key, path) = value.split_once('=').ok_or("--put expects <store-key>=<local-file>")?;
                        extra_kv.push((key.to_string(), read(path)?));
                    }
                    "--tree" => {
                        let (prefix, dir) = value.split_once('=').ok_or("--tree expects <store-prefix>=<local-dir>")?;
                        let prefix = prefix.trim_end_matches('/');
                        let tree = store_img::collect_tree(Path::new(dir), &|rel| {
                            !rel.starts_with(".git/") && !rel.contains("/.git/")
                        })?;
                        for (rel, data) in tree {
                            extra_kv.push((format!("{prefix}/{rel}"), data));
                        }
                    }
                    _ => return Err(format!("store: unknown option {flag}")),
                }
            }
            for (key, value) in &mut extra_kv {
                if key == "/sys/makepad-jit.elf" {
                    *value = store_img::maybe_compress_jit(std::mem::take(value), compress_jit)?;
                }
            }
            let blocks = mib.checked_mul(256).ok_or("store size overflow")?;
            let (bytes, s) = store_img::build_with_git_packs(blocks, &std, &drivers, &extra_kv, git_pack, commercial_git_pack)?;
            write(arg(1)?, &bytes)?;
            println!("makepad-store: {} blocks, std bundle {} files ({} bytes), {} kv keys, {} bytes free",
                s.blocks, s.std_files, s.std_bytes, s.kv_count, s.free_bytes);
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
        "std-bundle" => {
            let std = store_img::collect_tree(Path::new(arg(1)?), &|_| true)?;
            let bytes = store_img::encode_std_bundle(&std)?;
            makepad_os_core::store::Bundle::parse(&bytes).map_err(|e| format!("bundle verify: {e:?}"))?;
            write(arg(2)?, &bytes)?;
            println!("std-bundle: {} files, {} bytes", std.len(), bytes.len());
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
