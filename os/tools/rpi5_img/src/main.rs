#![forbid(unsafe_code)]

use rpi5_img::{image, Build, Progress};
use std::{collections::BTreeMap, fs::File, path::Path, process::ExitCode};
pub use rpi5_img::x86_esp_image;
// Same enumeration, elevation and read-back code as the graphical installer.
#[path = "../../../../apps/makepados_installer/src/usb_stick.rs"]
pub mod usb_stick;
use usb_stick::{DriveAddr, UsbDrive};

const USAGE: &str = r#"makepad-rpi5-img build-sd-image --out FILE.img [--dtb FILE] [--jit-elf FILE] [--stage1 FILE [--recovery]] [--home-mib N]
makepad-rpi5-img stage-tryboot --out NEW_DIRECTORY
  Both accept [--repo TRUSTED_CHECKOUT] [--kernel IMAGE_OR_ELF] [--no-prewarm].
  The default builds board-rpi5 in the current checkout and runs jit-prewarm.
  Build scripts and macros can run on this computer.
makepad-rpi5-img write-sd --list
makepad-rpi5-img write-sd --image FILE.img --dry-run [--device DEVICE]
makepad-rpi5-img write-sd --image FILE.img --device DEVICE --confirm-erase DEVICE
  The last command erases the entire selected USB card and verifies read-back."#;

fn parse<'a>(args: &'a [String], values: &[&str], switches: &[&str]) -> Result<BTreeMap<&'a str, &'a str>, String> {
    let mut flags = BTreeMap::new();
    let mut iter = args.iter().map(String::as_str);
    while let Some(key) = iter.next() {
        let value = if switches.contains(&key) { "" } else if values.contains(&key) {
            iter.next().filter(|v| !v.starts_with("--") && !v.is_empty()).ok_or_else(|| format!("{key} needs a value"))?
        } else { return Err(format!("Unknown option {key}")); };
        if flags.insert(key, value).is_some() { return Err(format!("Duplicate option {key}")); }
    }
    Ok(flags)
}

fn write_sd(args: &[String], progress: &mut dyn FnMut(Progress)) -> Result<String, String> {
    if args == ["--list"] {
        let scan = usb_stick::scan(false)?;
        let mut lines = vec![scan.summary()];
        lines.extend(scan.drives.iter().map(UsbDrive::label));
        return Ok(lines.join("\n"));
    }
    let flags = parse(args, &["--image", "--device", "--confirm-erase"], &["--dry-run"])?;
    let dry = flags.contains_key("--dry-run");
    let device = flags.get("--device").copied();
    if dry && flags.contains_key("--confirm-erase") {
        return Err("Choose dry run or confirmed erase".into());
    }
    if !dry && (device.is_none() || flags.get("--confirm-erase").copied() != device) {
        return Err("To erase the card repeat its device name after --confirm-erase".into());
    }
    let image = Path::new(flags.get("--image").ok_or("Missing --image")?).canonicalize().map_err(|e| e.to_string())?;
    if !image.is_file() { return Err("Expected a regular SD image file".into()); }
    let bytes = image::check_file(&mut File::open(&image).map_err(|e| e.to_string())?)?;
    let drive = if let Some(device) = device {
        let addr = DriveAddr::parse(device)?;
        usb_stick::scan(false)?.drives.into_iter().find(|d| d.addr == addr)
            .ok_or_else(|| format!("{device} is not a verified removable disk. Use write-sd --list."))?
    } else {
        let mut drive = UsbDrive::simulated();
        drive.bytes = bytes;
        drive
    };
    usb_stick::write_card(&image, &drive, dry, progress)
}

fn run(args: &[String], progress: &mut dyn FnMut(Progress)) -> Result<String, String> {
    let Some((cmd, rest)) = args.split_first() else { return Err(USAGE.into()) };
    let mut values = vec!["--repo", "--out", "--kernel"];
    let mut switches = vec!["--no-prewarm"];
    match cmd.as_str() {
        "write-sd" => return write_sd(rest, progress),
        "build-sd-image" => {
            values.extend(["--jit-elf", "--stage1", "--dtb", "--home-mib"]);
            switches.push("--recovery");
        }
        "stage-tryboot" => {}
        "--help" | "-h" => return Ok(USAGE.into()),
        _ => return Err(format!("Unknown command {cmd}\n{USAGE}")),
    }
    let flags = parse(rest, &values, &switches)?;
    let out = Path::new(flags.get("--out").ok_or("Missing --out")?);
    let mut build = Build::new(flags.get("--repo").copied().unwrap_or(".").into());
    build.kernel = flags.get("--kernel").map(Into::into);
    build.prewarm = !flags.contains_key("--no-prewarm");
    if cmd == "stage-tryboot" {
        build.stage_tryboot(out, progress)?;
        Ok(format!("Copy {} to the Pi over SSH. From the kit directory run sudo sh ./deploy-tryboot.sh", out.display()))
    } else {
        build.jit_elf = flags.get("--jit-elf").map(Into::into);
        build.stage1 = flags.get("--stage1").map(Into::into);
        if let Some(size) = flags.get("--home-mib") {
            build.home_mib = size.parse().map_err(|_| "Expected a whole number of MiB")?;
        }
        build.recovery = flags.contains_key("--recovery");
        build.dtb = flags.get("--dtb").map(Into::into);
        if build.dtb.is_none() {
            eprintln!("Warning: no stock DTB. Bare EEPROM test only. Normal MakepadOS boot requires --dtb.");
        }
        build.build_sd_image(out, progress)?;
        Ok(format!("SD image saved to {}", out.display()))
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|s| s == usb_stick::HELPER_ARG) {
        return ExitCode::from(usb_stick::helper_main(&args).unwrap_or(1) as u8);
    }
    let mut last = None;
    match run(&args, &mut |p| {
        let percent = p.done.saturating_mul(100) / p.total.max(1);
        if last != Some((p.stage, percent)) {
            eprintln!("{}  {percent}%  {}", p.stage, x86_esp_image::mib(p.bytes));
            last = Some((p.stage, percent));
        }
    }) {
        Ok(msg) => { println!("{msg}"); ExitCode::SUCCESS }
        Err(e) => { eprintln!("makepad-rpi5-img: {e}"); ExitCode::FAILURE }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambiguous_or_unconfirmed_writes_never_start() {
        for args in [
            "write-sd --device example",
            "write-sd --device example --confirm-erase other",
            "write-sd --dry-run --confirm-erase example",
            "write-sd --dry-run --dry-run",
            "stage-tryboot --dtb file",
            "build-sd-image --repo --out file",
        ] {
            let input: Vec<_> = args.split_whitespace().map(str::to_string).collect();
            assert!(run(&input, &mut |_| panic!("unexpected progress")).is_err());
        }
    }
}
