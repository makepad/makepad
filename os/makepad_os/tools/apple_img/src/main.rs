//! Offline host tool. Inputs are regular files. m1n1 consumes the gzip member and then
//! checks the following DTB's board compatible against the machine it is running on.
use makepad_os_core::apple_silicon::{ApplePlatformInfo, APPLE_SOC_TABLE, PAGE_SIZE_16K};
use makepad_os_core::arm64::ImageHeader;
use makepad_os_core::dtb::DtbView;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, String>;

fn platform(bytes: &[u8]) -> Result<ApplePlatformInfo<'_>> {
    let view = DtbView::parse(bytes).map_err(|e| format!("invalid FDT ({e:?})"))?;
    if view.total_size() != bytes.len() {
        return Err("data after FDT totalsize".into());
    }
    ApplePlatformInfo::from_dtb(&view)
        .ok_or_else(|| "expected an Apple Silicon root compatible and valid platform description".into())
}

fn validate_image(bytes: &[u8]) -> Result<()> {
    let header =
        ImageHeader::parse(bytes).map_err(|_| "expected a 64-byte ARM64 Image header with ARM\\x64 magic at offset 0x38")?;
    if header.flags & 7 != 4 {
        return Err("expected a little-endian 16 KiB Image (build the kernel with --features page-16k)".into());
    }
    if header.text_offset % PAGE_SIZE_16K as u64 != 0 {
        return Err("Image text_offset must be 16 KiB aligned".into());
    }
    if header.image_size < bytes.len() as u64 {
        return Err("Image runtime size is smaller than the file".into());
    }
    Ok(())
}

fn pack(image: &[u8], dtb: &[u8]) -> Result<Vec<u8>> {
    validate_image(image)?;
    if dtb.len() > 2 << 20 {
        return Err("FDT exceeds the 2 MiB arm64 boot protocol limit".into());
    }
    platform(dtb)?;
    // Only a self-delimiting kernel member can be followed by another m1n1 payload.
    let mut bundle = makepad_fast_inflate::gzip_compress(image, 6);
    bundle.extend_from_slice(dtb);
    Ok(bundle)
}

fn matrix(out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "{:11} {:3} {:5} {:3} {:5} {:3} {:5}  Target", "Compatible", "SoC", "Tier", "AIC", "DART", "AGX", "Bytes")?;
    for s in APPLE_SOC_TABLE {
        writeln!(
            out,
            "{} {:3} {:5} {:3} {:?} {:?} {:5}  {:?}",
            s.compatible,
            format!("{:?}", s.gen),
            format!("{:?}", s.tier),
            format!("{:?}", s.aic),
            s.dart,
            s.agx,
            s.page_size,
            s.support_tier
        )?;
    }
    #[cfg(target_os = "macos")]
    {
        let host = std::process::Command::new("/usr/sbin/sysctl").args(["-n", "machdep.cpu.brand_string"]).output();
        let chip = host.ok().filter(|o| o.status.success()).and_then(|o| String::from_utf8(o.stdout).ok());
        writeln!(out, "Host: {}", chip.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("unavailable"))?;
    }
    Ok(())
}

fn inspect(bytes: &[u8], out: &mut impl Write) -> Result<()> {
    let info = platform(bytes)?;
    show_platform(&info, out).map_err(|e| e.to_string())
}

fn show_platform(info: &ApplePlatformInfo, out: &mut impl Write) -> io::Result<()> {
    if let Some(s) = info.soc {
        writeln!(out, "SoC: {:?} {:?} ({})\nDART: {:?}\nAGX: {:?}", s.gen, s.tier, s.compatible, s.dart, s.agx)?;
    } else {
        writeln!(out, "SoC: unregistered Apple platform\nDART: unknown\nAGX: unknown")?;
    }
    writeln!(out, "CPUs: {} performance, {} efficiency, {} unclassified", info.p_cores, info.e_cores, info.other_cores)?;
    match info.aic {
        Some(a) => {
            writeln!(out, "AIC: {:?} at {:#x}, {} die(s) from DT topology", a.gen, a.registers.base, a.die_count)?;
            if let Some(e) = a.event {
                writeln!(out, "AIC event: {:#x}", e.base)?;
            }
        }
        None => match info.soc {
            Some(s) => writeln!(out, "AIC: absent (SoC expects {:?})", s.aic)?,
            None => writeln!(out, "AIC: absent")?,
        },
    }
    match info.uart {
        Some(u) => writeln!(out, "UART: S5L at {:#x} + {:#x}", u.base, u.size)?,
        None => writeln!(out, "UART: absent")?,
    }
    match info.simplefb {
        Some(f) => writeln!(
            out,
            "simplefb: {}x{} {:?}, stride {}, at {:#x} + {:#x}",
            f.width, f.height, f.format, f.stride, f.phys_base, f.size
        )?,
        None => writeln!(out, "simplefb: absent or unsupported")?,
    }
    for r in info.reserved_memory.as_slice() {
        writeln!(out, "Reserved: {:#x} + {:#x}", r.base, r.size)?;
    }
    if info.reserved_memory.dropped != 0 {
        writeln!(out, "{} additional reserved ranges", info.reserved_memory.dropped)?;
    }
    Ok(())
}

fn input(path: &Path) -> Result<(PathBuf, Vec<u8>)> {
    if path.starts_with("/dev") {
        return Err("expected a regular input file".into());
    }
    let path = path.canonicalize().map_err(|e| format!("{}: {e}", path.display()))?;
    if path.starts_with("/dev") || !path.is_file() {
        return Err(format!("expected a regular input file: {}", path.display()));
    }
    let mut file = File::open(&path).map_err(|e| e.to_string())?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("input changed file type".into());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    Ok((path, bytes))
}

/// Write a sibling temporary and rename so a short write cannot destroy a previous bundle.
fn output(path: &Path, inputs: &[PathBuf], bundle: &[u8]) -> Result<()> {
    let name = path.file_name().ok_or("expected an output filename")?;
    let dir =
        path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")).canonicalize().map_err(|e| e.to_string())?;
    let path = dir.join(name);
    if dir.starts_with("/dev") || inputs.contains(&path) {
        return Err("output must be a separate regular file".into());
    }
    match fs::symlink_metadata(&path) {
        Ok(m) if !m.is_file() => return Err("output must be a regular file".into()),
        #[cfg(unix)]
        Ok(dest) => {
            use std::os::unix::fs::MetadataExt;
            for input in inputs {
                let src = fs::metadata(input).map_err(|e| e.to_string())?;
                if (src.dev(), src.ino()) == (dest.dev(), dest.ino()) {
                    return Err("output aliases an input".into());
                }
            }
        }
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.to_string()),
        _ => {}
    }
    let mut seq = 0u64;
    let (temp, mut file) = loop {
        let mut staging = OsString::from(".");
        staging.push(name);
        staging.push(format!(".{}.{seq}.tmp", std::process::id()));
        let tmp = dir.join(staging);
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => seq += 1,
            Err(e) => return Err(e.to_string()),
        }
    };
    let written = file.write_all(bundle).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = written.and_then(|()| fs::rename(&temp, path)) {
        let _ = fs::remove_file(temp);
        return Err(e.to_string());
    }
    Ok(())
}

fn run(args: &[OsString], out: &mut impl Write) -> Result<()> {
    match args {
        [cmd] if cmd == "matrix" => matrix(out).map_err(|e| e.to_string()),
        [cmd, dtb] if cmd == "inspect" => inspect(&input(Path::new(dtb))?.1, out),
        [cmd, image, dtb, dest] if cmd == "pack" => {
            let (image_path, image) = input(Path::new(image))?;
            let (dtb_path, dtb) = input(Path::new(dtb))?;
            let bundle = pack(&image, &dtb)?;
            output(Path::new(dest), &[image_path, dtb_path], &bundle)
        }
        _ => Err("usage: apple-img matrix | inspect <dtb> | pack <Image> <dtb> <out.bin>".into()),
    }
}

fn main() -> std::process::ExitCode {
    match run(&std::env::args_os().skip(1).collect::<Vec<_>>(), &mut io::stdout().lock()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("apple-img: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::arm64::{branch_to, IMAGE_HEADER_LEN};

    fn image() -> Vec<u8> {
        let header = ImageHeader { code0: branch_to(64), text_offset: 0, image_size: 0x8000, flags: 0xc };
        let mut bytes = header.encode().to_vec();
        bytes.extend((0..256).map(|i| i as u8));
        bytes
    }

    fn fdt() -> Vec<u8> {
        // Root-only v17 tree with two compatibles and a complete reservation terminator.
        let compatible = b"apple,j-test\0apple,t8132\0";
        let mut structure = vec![0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 3];
        structure.extend((compatible.len() as u32).to_be_bytes());
        structure.extend([0; 4]);
        structure.extend(compatible);
        structure.resize(structure.len().next_multiple_of(4), 0);
        structure.extend([0, 0, 0, 2, 0, 0, 0, 9]);
        let s = structure.len() as u32;
        let header = [0xd00dfeed, 56 + s + 11, 56, 56 + s, 40, 17, 16, 0, 11, s];
        let mut bytes: Vec<_> = header.into_iter().flat_map(u32::to_be_bytes).collect();
        bytes.extend([0; 16]);
        bytes.extend(structure);
        bytes.extend(b"compatible\0");
        bytes
    }

    #[test]
    fn m1n1_consumes_one_image_member_then_the_complete_fdt() {
        let (image, dtb) = (image(), fdt());
        let bundle = pack(&image, &dtb).unwrap();
        let mut unpacked = vec![0; image.len()];
        let (consumed, written) = makepad_fast_inflate::gzip_decompress(&bundle, &mut unpacked).unwrap();
        assert_eq!(written, image.len());
        assert_eq!(unpacked, image);
        assert_eq!(&bundle[consumed..], dtb);
        assert_eq!(platform(&bundle[consumed..]).unwrap().soc.unwrap().compatible, "apple,t8132");
        let mut corrupt = bundle;
        corrupt[consumed - 8] ^= 1;
        assert!(makepad_fast_inflate::gzip_decompress(&corrupt, &mut unpacked).is_err(), "damaged Image checksum");
    }

    #[test]
    fn invalid_image_and_dtb_are_rejected_before_output() {
        let (image, dtb) = (image(), fdt());
        assert!(pack(&image[..IMAGE_HEADER_LEN - 1], &dtb).is_err());
        for (at, v) in [(0x38, 0), (24, 0xa), (24, 0xd), (24, 0xe), (8, 1), (17, 0)] {
            let mut bad = image.clone();
            bad[at] = v;
            assert!(pack(&bad, &dtb).is_err(), "Image byte {at} = {v}");
        }
        let mut foreign = dtb.clone();
        let offset = foreign.windows(6).rposition(|s| s == b"apple,").unwrap();
        foreign[offset..offset + 6].copy_from_slice(b"other,");
        assert!(pack(&image, &foreign).is_err());
        assert!(pack(&image, &dtb[..dtb.len() - 1]).is_err());
        assert!(pack(&image, &[dtb.as_slice(), &[1]].concat()).is_err());
    }

    #[test]
    fn cli_regular_files_and_input_alias_protection() {
        let root = std::env::temp_dir().join(format!("apple-img-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        struct Temp(PathBuf);
        impl Drop for Temp {
            fn drop(&mut self) {
                fs::remove_dir_all(&self.0).unwrap();
            }
        }
        let _dir = Temp(root.clone());
        let (kernel, tree, dest) = (root.join("Image"), root.join("tree.dtb"), root.join("out.bin"));
        fs::write(&kernel, image()).unwrap();
        fs::write(&tree, fdt()).unwrap();
        let cmd = |p: &Path| [OsString::from("pack"), kernel.clone().into(), tree.clone().into(), p.as_os_str().into()];
        run(&cmd(&dest), &mut Vec::new()).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), pack(&image(), &fdt()).unwrap());
        let mut text = Vec::new();
        run(&["inspect".into(), tree.clone().into()], &mut text).unwrap();
        assert!(String::from_utf8(text).unwrap().contains("M4 Base (apple,t8132)"));
        assert!(run(&cmd(&tree), &mut Vec::new()).is_err());
        assert_eq!(fs::read(&tree).unwrap(), fdt());
        #[cfg(unix)]
        {
            let link = root.join("symlink");
            std::os::unix::fs::symlink(&kernel, &link).unwrap();
            assert!(run(&cmd(&link), &mut Vec::new()).is_err());
            let alias = root.join("hardlink");
            fs::hard_link(&kernel, &alias).unwrap();
            assert!(run(&cmd(&alias), &mut Vec::new()).is_err());
            assert!(input(Path::new("/dev/null")).is_err());
        }
        assert!(input(&root).is_err());
    }
}
