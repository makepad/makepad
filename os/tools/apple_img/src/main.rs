//! Host tool for Apple boot images, device trees, and the stage-1 CDC console.
//! For a packed file, the chain loader consumes the gzip member and then
//! checks the following DTB's board compatible against the machine it is running on.
//! `stage1` packs the pure-Rust stage-1 for `kmutil configure-boot`; `status`, `prepare`,
//! `install` and `uninstall` are the installer (installer.rs); `stage-brcm-fw` copies this Mac's
//! own Broadcom Bluetooth firmware onto a MakepadOS volume (brcm_fw.rs).
mod brcm_fw;
mod bt_keys;
mod hv_analyze;
mod hv_host;
mod install_script;
mod installer;
mod net_host;
#[path = "../../dho900_img/src/ota_key.rs"]
mod ota_key;
pub mod ota_wire;
mod store_patch;
mod usb_host;
mod xnu_loader;

use makepad_os_apple_core::apple_adt::{AdtView, synthesize_apple_fdt, MAX_FDT_SIZE};

use makepad_os_apple_core::apple_macho::{pack_stage1_with_kernel, validate_stage1, Stage1Format, STAGE1_VMA_BASE};
use makepad_os_apple_core::apple_silicon::{ApplePlatformInfo, APPLE_SOC_TABLE, PAGE_SIZE_16K};
use makepad_os_core::arm64::ImageHeader;
use makepad_os_core::dtb::DtbView;
use makepad_os_core::elf::{ParsedElf64, EM_AARCH64};
use makepad_os_core::kernel_verify::{verify_arm64_kernel_image, KEXEC_MAX_BYTES};
use std::ffi::{OsStr, OsString};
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
        return Err("expected a little-endian 16 KiB Image (makepad os build kernel --board apple-m4)".into());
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
    // Only a self-delimiting kernel member can be followed by another chain-loader payload.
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

/// Packs a stage-1 ELF into the flat `--raw` image or the six-segment SPTM Mach-O,
/// optionally embedding a verified 16 KiB Stage-2 ARM64 `Image` inside `__LINKEDIT` (`MKPKRN01`).
fn stage1(elf: &[u8], fmt: Stage1Format, kernel: Option<&[u8]>, out: &mut impl Write) -> Result<Vec<u8>> {
    let layout = validate_stage1(elf).map_err(|e| format!("stage-1 ELF rejected: {e:?}"))?;
    let kernel_len = kernel.map_or(0, <[u8]>::len);
    let total = layout
        .total_bytes_with_kernel(kernel_len)
        .ok_or("embedded Stage-2 kernel size overflow")?;
    let mut image = vec![0; total];
    let r = pack_stage1_with_kernel(elf, fmt, kernel, &mut image)
        .map_err(|e| format!("stage-1 ELF rejected: {e:?}"))?;
    writeln!(
        out,
        "stage1 {fmt:?}: __TEXT {:#x} + __TEXT_EXEC {:#x} + __TEXT_BOOT_EXEC @{:#x} + __PRELINK_INFO @{:#x} + __DATA @{:#x} {:#x} + __LINKEDIT @{:#x} (kernel {} B) = {:#x} bytes, {} R_AARCH64_RELATIVE (all in __DATA), kcep = {:#x} + {:#x}",
        r.ro_bytes, r.exec_bytes, r.boot_exec_offset, r.prelink_offset, r.data_offset, r.data_bytes,
        r.linkedit_offset, kernel_len, r.total_bytes, r.rela_count, STAGE1_VMA_BASE, r.boot_exec_offset
    )
    .map_err(|e| e.to_string())?;
    Ok(image)
}

/// Flattens the kernel ELF's `PT_LOAD` segments into the raw arm64 `Image` a loader copies as
/// is: byte 0 is the lowest segment's first byte (the Image header, `text_offset` 0), segments
/// sit at their offset from it with the linker's alignment gaps zeroed, and the file ends with
/// the last file-backed byte. BSS stays out of the file; the header's `image_size` covers it.
/// Cost: one pass over the ELF, the Image is at most 16 MiB.
fn elf_to_image(elf: &[u8], out: &mut impl Write) -> Result<Vec<u8>> {
    let parsed = ParsedElf64::parse_pie(elf, EM_AARCH64).map_err(|e| format!("kernel ELF rejected: {e:?}"))?;
    if parsed.tls.is_present() {
        return Err("kernel ELF rejected: a flat Image cannot carry PT_TLS".into());
    }
    let segments = parsed.segments();
    let base = segments.iter().map(|s| s.vaddr).min().ok_or("kernel ELF has no PT_LOAD segment")?;
    let file_end = segments.iter().map(|s| s.vaddr + s.filesz).max().unwrap_or(base);
    let mem_end = segments.iter().map(|s| s.vaddr + s.memsz).max().unwrap_or(base);
    if parsed.entry_va != base {
        return Err(format!("entry {:#x} is not the Image header at the first PT_LOAD byte {base:#x}", parsed.entry_va));
    }
    let len = usize::try_from(file_end - base)
        .ok()
        .filter(|&n| n <= KEXEC_MAX_BYTES)
        .ok_or("flattened Image exceeds the 16 MiB arm64 kernel limit")?;
    let mut image = vec![0; len];
    for s in segments {
        let at = (s.vaddr - base) as usize;
        // ParsedElf64 bounds every segment's file range and rejects overlapping segments.
        image[at..at + s.filesz as usize].copy_from_slice(&elf[s.offset as usize..(s.offset + s.filesz) as usize]);
    }
    validate_image(&image)?;
    let header = ImageHeader::parse(&image).map_err(|_| "flattened Image has no header")?;
    if header.image_size < mem_end - base {
        return Err(format!("Image image_size {:#x} does not cover the BSS end {:#x}", header.image_size, mem_end - base));
    }
    let info = verify_arm64_kernel_image(&image).map_err(|e| format!("flattened Image rejected: {e:?}"))?;
    writeln!(
        out,
        "Image: {len:#x} bytes from {} PT_LOAD segments at {base:#x}, image_size {:#x} (BSS included), 16 KiB pages",
        segments.len(),
        info.image_size
    )
    .map_err(|e| e.to_string())?;
    Ok(image)
}

const USAGE: &str = "usage: apple-img matrix | inspect <dtb> | pack <Image> <dtb> <out.bin>
       | owner-pk --owner-key <seed file> (print MAKEPAD_OWNER_PK for the trusted stub build)
       | make-image --kernel <Image> --out <file.mkpos.img> [--owner-key <seed file>] [--jit-cache <pack>]
                    [--app wm|dso] [--jit-elf <file>] [--std-bundle <file>] [--git-pack <file>]
                    [--commercial-pack <file>] [--home-mib N] (uses makepad-kvm make-image --arch aarch64)
       | stage1 [--raw|--macho] [--kernel <Image>] <in.elf> <out> | elf-to-image <in.elf> <out.Image>
       | inspect-adt <adt> | adt-to-fdt <adt> <out.dtb>
       | patch-adt <in.adt> <out.adt> [--hide-usb <0..9>] [--boot-args <str>]
       | hv-analyze <trace.log> [--adt <adt_file>] [--engine ave|avd|scaler0|jpeg|all-video|all] [--top <N>]
       | ping <dev> | reboot <dev> | tty <dev> | pull-adt <dev> <out.adt> | hotload <dev> <Image_or_gz> [dtb]
       | trace <device> on|off|status|dump|gpu (gpu prints a stopped capture as JSON Lines)
       | ram-store <dev> <store.img[.lz4]> [--follow]
       | flash-store <dev> <store.img[.lz4]> (alias store-flash; writes the verified MakepadOS-Store over USB-C and reboots)
       | refresh-system <dev> <store.img.lz4> (cold boot only; preserves user data and settings)
       | store-put <dev> </firmware/...|/etc/bt/paired.bin|/etc/bt/bd_addr|/etc/ota.key> <file> (writes one firmware or checked
         Bluetooth key into the running board's store, or provisions the TCP OTA key of a board that holds none)
       | patch-store --store <store.img[.lz4]> [--jit-cache <pack> [--slabs <slabs.bundle>]] [--ota-key <key>|random] [--put <key>=<file> | --put-str <key>=<text>]...
       | unpack-store <in.store[.lz4]> <out.store.img>
       | hv <dev> <ping|rd|wr|mem-rd|mem-wr|watch-add|watch-del|watch-clear|watch-list|trace|guest|guest-load|agx-submit|jit-exec> ...
       | net-ping [--iface <ifname>] [--ota-key <key>] <ipv4[:port]>
       | net-reboot [--iface <ifname>] [--ota-key <key>] <ipv4[:port]>
       | net-hotload [--iface <ifname>] [--ota-key <key>] <ipv4[:port]> <Image_or_gz> [dtb]
         Ethernet OTA uses UDP port 9000 by default (MKP_OTA_KEY or --ota-key, six words or 64 hex digits, signs Reboot/KernelKexec). On macOS, --iface selects the outgoing interface.
       | net status|refresh-system|put-pool|put-vm|apply [--ota-key-file <file>] <ipv4[:port]> ... (a running image's
         authenticated TCP OTA service, port 9001: `apple-img net` prints each verb's arguments)
       | status
       | prepare --stage1 <makepad-stage1.bin> [--macho <makepad-stage1.macho>] [--volume <name>]
                 [--target-volume /Volumes/<name>] [--out-dir <dir>] [--into-store <store.img[.lz4]>]
                 [--keep-fleet-keys | --no-fleet-keys] [--no-bt-fw] [--no-bt-keys] [--dry-run]
       | prepare --create-stub-guide [--volume <name>] [--size-gb <n>] [--apply-volume]
       | install <prepare options>
       | stage-v17 --stage1-elf <stage1.elf> --kernel <Image> --store <store.img[.lz4]> --out-dir <dir>
                   [--volume <MakepadOS-Data>] [--hostname <mini>] [--desklink-port <8790>] [--dry-run]
       | uninstall [--volume <name>] [--dry-run]
       | stage-brcm-fw (--auto | --chip <4377|4378|4387|4388> --rev <c2> --board <board>) [--vendor <usi|amkor|all>]
                       [--source <dir>] (--target-volume /Volumes/<name> | --into-store <store.img[.lz4]>)
       | stage-bt-keys [--from-macos | --from-xml-dir <dir>] [--filter <substr>] [--reverse-link-key]
                       (--target-volume /Volumes/<name> | --into-store <store.img[.lz4]>)
       | stage-fleet-keys [--fleet-dir <dir>] [--hostname <name>]
                          (--target-volume /Volumes/<name> | --into-store <store.img[.lz4]>)
       | sync-host-assets [--no-bt-fw] [--no-bt-keys] [--no-fleet-keys] [--reverse-link-key]
                          (--target-volume /Volumes/<name> | --into-store <store.img[.lz4]>)";

fn run(args: &[OsString], out: &mut impl Write) -> Result<()> {
    match args {
        [cmd, rest @ ..] if cmd == "make-image" || cmd == "owner-pk" => {
            // Share the installer command, owner-key handling and signed readback with KVM/HVF.
            let tool = std::env::var_os("MAKEPAD_KVM").unwrap_or_else(|| "makepad-kvm".into());
            let mut kvm = std::process::Command::new(tool);
            kvm.arg(cmd);
            if cmd == "make-image" { kvm.args(["--arch", "aarch64"]); }
            let status = kvm.args(rest).status().map_err(|e| format!("start makepad-kvm (set MAKEPAD_KVM): {e}"))?;
            if status.success() { Ok(()) } else { Err(format!("{} failed: {status}", cmd.to_string_lossy())) }
        }
        [cmd, rest @ ..] if cmd == "stage1" => {
            let mut fmt = Stage1Format::Raw;
            let mut kernel_arg: Option<&OsStr> = None;
            let mut pos: Vec<&OsStr> = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].to_str() {
                    Some("--raw") => fmt = Stage1Format::Raw,
                    Some("--macho") => fmt = Stage1Format::Macho,
                    Some("--kernel") if i + 1 < rest.len() => {
                        i += 1;
                        kernel_arg = Some(rest[i].as_os_str());
                    }
                    _ => pos.push(rest[i].as_os_str()),
                }
                i += 1;
            }
            let [elf, dest] = pos.as_slice() else { return Err(USAGE.into()) };
            let (elf_path, elf) = input(Path::new(elf))?;
            let kernel = kernel_arg.map(|k| input(Path::new(k))).transpose()?;
            let image = stage1(&elf, fmt, kernel.as_ref().map(|(_, b)| b.as_slice()), out)?;
            let mut inputs = vec![elf_path];
            if let Some((kp, _)) = kernel {
                inputs.push(kp);
            }
            output(Path::new(dest), &inputs, &image)
        }
        [cmd, elf, dest] if cmd == "elf-to-image" => {
            let (elf_path, elf) = input(Path::new(elf))?;
            let image = elf_to_image(&elf, out)?;
            output(Path::new(dest), &[elf_path], &image)
        }
        [cmd, file] if cmd == "inspect-adt" => {
            let (_, bytes) = input(Path::new(file))?;
            let adt = AdtView::parse(&bytes).map_err(|e| format!("invalid ADT: {e:?}"))?;
            let hw = adt.summarize().map_err(|e| format!("ADT discovery: {e:?}"))?;
            writeln!(out, "chip {:#x}, board {:#x}, {} die(s)", hw.chip_id, hw.board_id, hw.die_count)
                .and_then(|_| writeln!(out, "AIC {:?}  WDT {:x?}", hw.aic, hw.wdt))
                .and_then(|_| writeln!(out, "S5L UART {:x?}  dockchannel UART {:x?}", hw.s5l_uart, hw.dockchannel_uart))
                .and_then(|_| writeln!(out, "USB-DRD/DART {:x?}  PMGR {:x?}", hw.usb_dfu, hw.pmgr))
                .and_then(|_| writeln!(out, "memory-map {:x?}", hw.reserved.as_slice())).map_err(|e| e.to_string())
        }
        [cmd, file, dest] if cmd == "adt-to-fdt" => {
            let (src, bytes) = input(Path::new(file))?;
            let adt = AdtView::parse(&bytes).map_err(|e| format!("invalid ADT: {e:?}"))?;
            let dram = adt.os_dram_region().ok_or("missing or invalid /chosen/dram-base or dram-size")?;
            let mut tree = vec![0; MAX_FDT_SIZE];
            let n = synthesize_apple_fdt(&adt, None, dram.base, dram.size, &[], &mut tree)
                .map_err(|e| format!("FDT synthesis: {e:?}"))?;
            output(Path::new(dest), &[src], &tree[..n])
        }
        [cmd, dev] if cmd == "ping" => usb_host::ping(Path::new(dev), out),
        [cmd, dev, action] if cmd == "trace" => usb_host::trace(Path::new(dev), action, out),
        [cmd, dev] if cmd == "reboot" => usb_host::reboot(Path::new(dev), out),
        [cmd, dev] if cmd == "tty" => usb_host::tty(Path::new(dev), out),
        [cmd, dev, dest] if cmd == "pull-adt" => usb_host::pull_adt(Path::new(dev), Path::new(dest)),
        [cmd, rest @ ..] if cmd == "patch-adt" => hv_host::patch_adt(rest, out),
        [cmd, rest @ ..] if cmd == "hv-analyze" => hv_analyze::hv_analyze_cmd(rest, out),
        [cmd, rest @ ..] if cmd == "pack-xnu" => xnu_loader::pack_xnu(rest, out),
        [cmd, rest @ ..] if cmd == "hv" => hv_host::hv_cmd(rest, out),
        [cmd, dev, image, rest @ ..] if cmd == "hotload" && rest.len() <= 1 =>
            usb_host::hotload(Path::new(dev), Path::new(image), rest.first().map(Path::new), out),
        [cmd, dev, store, rest @ ..] if cmd == "ram-store" && (rest.is_empty() || matches!(rest, [flag] if flag == "--follow")) =>
            usb_host::send_store(Path::new(dev), Path::new(store), makepad_os_core::ota::PushKind::GuestBlob, !rest.is_empty(), out),
        [cmd, dev, store] if cmd == "flash-store" || cmd == "store-flash" =>
            usb_host::send_store(Path::new(dev), Path::new(store), makepad_os_core::ota::PushKind::FlashStore, false, out),
        [cmd, dev, store] if cmd == "refresh-system" =>
            usb_host::send_store(Path::new(dev), Path::new(store), makepad_os_core::ota::PushKind::RefreshSystem, false, out),
        [cmd, dev, key, file] if cmd == "store-put" =>
            usb_host::store_put(Path::new(dev), key.to_str().ok_or("store key is not UTF-8")?, Path::new(file), out),
        [cmd, rest @ ..] if cmd == "patch-store" => store_patch::patch_store_cmd(rest, out),
        [cmd, rest @ ..] if cmd == "unpack-store" => store_patch::unpack_store_cmd(rest, out),
        [cmd, rest @ ..] if matches!(cmd.to_str(), Some("net-ping" | "net-reboot" | "net-hotload")) => {
            let mut iface: Option<&OsStr> = None;
            let mut key_arg: Option<&OsStr> = None;
            let mut args = rest;
            loop {
                match args {
                    [flag, val, tail @ ..] if flag == "--iface" && iface.is_none() => {
                        iface = Some(val.as_os_str());
                        args = tail;
                    }
                    [flag, val, tail @ ..] if flag == "--ota-key" && key_arg.is_none() => {
                        key_arg = Some(val.as_os_str());
                        args = tail;
                    }
                    _ => break,
                }
            }
            let ota_key = net_host::resolve_ota_key(key_arg)?;
            let [target, files @ ..] = args else { return Err(USAGE.into()) };
            let target = net_host::parse_target(target, makepad_os_core::abi::NET_SAFE_UDP_PORT)?;
            match (cmd.to_str(), files) {
                (Some("net-ping"), []) => net_host::net_ping(target, iface, ota_key.as_ref(), out),
                (Some("net-reboot"), []) => net_host::net_reboot(target, iface, ota_key.as_ref(), out),
                (Some("net-hotload"), [image, dtb @ ..]) if dtb.len() <= 1 =>
                    net_host::net_hotload(target, iface, ota_key.as_ref(), Path::new(image), dtb.first().map(Path::new), out),
                _ => Err(USAGE.into()),
            }
        }
        [cmd, rest @ ..] if cmd == "net" => net_host::net_cmd(rest, out),
        [cmd] if cmd == "status" => installer::status(out),
        [cmd, rest @ ..] if cmd == "prepare" => installer::prepare(rest, out),
        [cmd, rest @ ..] if cmd == "install" => installer::install(rest, out),
        [cmd, rest @ ..] if cmd == "stage-v17" => installer::stage_v17(rest, out),
        [cmd, rest @ ..] if cmd == "uninstall" => installer::uninstall(rest, out),
        [cmd, rest @ ..] if cmd == "stage-brcm-fw" => brcm_fw::run(rest, out),
        [cmd, rest @ ..] if cmd == "stage-bt-keys" => bt_keys::run(rest, out),
        [cmd, rest @ ..] if cmd == "stage-fleet-keys" => bt_keys::run_stage_fleet_keys(rest, out),
        [cmd, rest @ ..] if cmd == "sync-host-assets" => bt_keys::run_sync_host_assets(rest, out),
        [cmd] if cmd == "matrix" => matrix(out).map_err(|e| e.to_string()),
        [cmd, dtb] if cmd == "inspect" => inspect(&input(Path::new(dtb))?.1, out),
        [cmd, image, dtb, dest] if cmd == "pack" => {
            let (image_path, image) = input(Path::new(image))?;
            let (dtb_path, dtb) = input(Path::new(dtb))?;
            let bundle = pack(&image, &dtb)?;
            output(Path::new(dest), &[image_path, dtb_path], &bundle)
        }
        _ => Err(USAGE.into()),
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

    pub(super) fn image() -> Vec<u8> {
        let header = ImageHeader { code0: branch_to(64), text_offset: 0, image_size: 0x8000, flags: 0xc };
        let mut bytes = header.encode().to_vec();
        bytes.extend((0..256).map(|i| i as u8));
        bytes
    }

    pub(super) fn fdt() -> Vec<u8> {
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

    /// A kernel ELF as the arm64 linker script lays it out: code (with the Image header first),
    /// constants and data with BSS, each 16 KiB aligned. `flags`/`machine` patch the header.
    fn kernel_elf(image_flags: u64, image_size: u64, data_flags: u32, machine: u16) -> Vec<u8> {
        const BASE: u64 = 0xffff_ffff_8000_0000;
        let header = ImageHeader { code0: branch_to(64), text_offset: 0, image_size, flags: image_flags };
        let mut text = header.encode().to_vec();
        text.extend((0..192).map(|i| i as u8));
        // (flags, vaddr offset, file offset, bytes, memsz)
        let segs = [(5u32, 0u64, 0x4000u64, text, 0x100u64), (4, 0x4000, 0x8000, vec![0xaa; 0x10], 0x10), (data_flags, 0x8000, 0xc000, vec![0x55; 0x20], 0x4000)];
        let mut elf = vec![0; 0xc020];
        elf[..4].copy_from_slice(b"\x7fELF");
        elf[4..7].copy_from_slice(&[2, 1, 1]);
        elf[16..18].copy_from_slice(&2u16.to_le_bytes());
        elf[18..20].copy_from_slice(&machine.to_le_bytes());
        elf[20..24].copy_from_slice(&1u32.to_le_bytes());
        elf[24..32].copy_from_slice(&BASE.to_le_bytes());
        elf[32..40].copy_from_slice(&64u64.to_le_bytes());
        elf[52..54].copy_from_slice(&64u16.to_le_bytes());
        elf[54..56].copy_from_slice(&56u16.to_le_bytes());
        elf[56..58].copy_from_slice(&3u16.to_le_bytes());
        for (i, (flags, va, off, bytes, memsz)) in segs.into_iter().enumerate() {
            let ph = &mut elf[64 + i * 56..][..56];
            ph[..4].copy_from_slice(&1u32.to_le_bytes());
            ph[4..8].copy_from_slice(&flags.to_le_bytes());
            for (at, v) in [(8, off), (16, BASE + va), (24, BASE + va), (32, bytes.len() as u64), (40, memsz), (48, 0x4000)] {
                ph[at..at + 8].copy_from_slice(&v.to_le_bytes());
            }
            elf[off as usize..off as usize + bytes.len()].copy_from_slice(&bytes);
        }
        elf
    }

    #[test]
    fn elf_to_image_flattens_segments_and_checks_the_16k_header() {
        let elf = kernel_elf(0xc, 0xc000, 6, EM_AARCH64);
        let mut log = Vec::new();
        let image = elf_to_image(&elf, &mut log).unwrap();
        assert_eq!(image.len(), 0x8020, "ends with the last file byte; BSS is the header's");
        assert_eq!(image[..0x100], elf[0x4000..0x4100], "header and code at offset 0");
        assert!(image[0x100..0x4000].iter().all(|&b| b == 0), "alignment gap zeroed");
        assert_eq!((&image[0x4000..0x4010], &image[0x8000..0x8020]), (&elf[0x8000..0x8010], &elf[0xc000..0xc020]));
        assert_eq!(verify_arm64_kernel_image(&image).unwrap().image_size, 0xc000);
        assert!(String::from_utf8(log).unwrap().contains("3 PT_LOAD segments"));
        for (bad, why) in [
            (kernel_elf(0xa, 0xc000, 6, EM_AARCH64), "4 KiB Image flags"),
            (kernel_elf(0xc, 0x8000, 6, EM_AARCH64), "image_size short of BSS"),
            (kernel_elf(0xc, 0xc000, 7, EM_AARCH64), "W+X segment"),
            (kernel_elf(0xc, 0xc000, 6, 0x3e), "x86_64 machine"),
            (elf[..0xc01f].to_vec(), "truncated segment"),
        ] {
            assert!(elf_to_image(&bad, &mut Vec::new()).is_err(), "{why}");
        }
    }

    #[test]
    fn loader_consumes_one_image_member_then_the_complete_fdt() {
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

        // Exercise both public ADT commands from disk, including the offline
        // DRAM source and protection of a previously valid output on failure.
        fn node(name: &[u8], props: &[(&str, &[u8])], children: &[Vec<u8>]) -> Vec<u8> {
            let mut out = ((props.len() + 1) as u32).to_le_bytes().to_vec();
            out.extend_from_slice(&(children.len() as u32).to_le_bytes());
            for (key, value) in std::iter::once(("name", name)).chain(props.iter().copied()) {
                let mut k = [0; 32];
                k[..key.len()].copy_from_slice(key.as_bytes());
                out.extend_from_slice(&k);
                out.extend_from_slice(&(value.len() as u32).to_le_bytes());
                out.extend_from_slice(value);
                out.resize(out.len().next_multiple_of(4), 0);
            }
            children.iter().for_each(|n| out.extend_from_slice(n));
            out
        }
        let adt_path = root.join("firmware.adt");
        let dram = 0x8_0000_0000u64;
        let size = 0x4000_0000u64;
        let chosen = node(b"chosen\0", &[("chip-id", &0x8132u32.to_le_bytes()),
            ("dram-base", &dram.to_le_bytes()), ("dram-size", &size.to_le_bytes())], &[]);
        let adt = node(b"device-tree\0", &[("target-type", b"J773gAP\0")], &[chosen]);
        fs::write(&adt_path, &adt).unwrap();
        let mut summary = Vec::new();
        run(&["inspect-adt".into(), adt_path.clone().into()], &mut summary).unwrap();
        assert!(String::from_utf8(summary).unwrap().contains("chip 0x8132"));
        let convert = ["adt-to-fdt".into(), adt_path.clone().into(), dest.clone().into()];
        run(&convert, &mut Vec::new()).unwrap();
        let converted = fs::read(&dest).unwrap();
        let parsed = DtbView::parse(&converted).unwrap();
        assert!(parsed.machine_is("apple,t8132"));
        assert_eq!(parsed.memory_regions().as_slice(), &[makepad_os_core::dtb::DtbMemRegion {base:dram, size}]);
        assert_eq!(&converted[20..24], &17u32.to_be_bytes());
        fs::write(&adt_path, &adt[..adt.len()-1]).unwrap();
        assert!(run(&convert, &mut Vec::new()).is_err());
        assert_eq!(fs::read(&dest).unwrap(), converted);

        let words = |v: &[u64]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
        let os = makepad_os_core::dtb::DtbMemRegion { base: 0x100_0135_4000, size: 0x3_df63_8000 };
        let map = node(b"carveout-memory-map", &[("region-id-24", &words(&[os.base, os.size]))], &[]);
        let chosen = node(b"chosen", &[
            ("chip-id", &0x8132u32.to_le_bytes()), ("dram-base", &0x100_0000_0000u64.to_le_bytes()),
            ("dram-size", &0x4_0000_0000u64.to_le_bytes()),
        ], &[map]);
        let aic = node(b"aic", &[
            ("compatible", b"aic,3\0"), ("reg", &words(&[0x3_8100_0000, 0x1cc000])),
            ("aic-iack-offset", &0x40000u64.to_le_bytes()),
        ], &[]);
        let wdt = node(b"wdt", &[("wdt-version", &2u32.to_le_bytes()), ("reg", &words(&[
            0x3_882b_0000, 0x4000, 0x3_882b_c224, 4, 0x3_882b_8008, 4, 0x3_882b_802c, 4,
        ]))], &[]);
        let mapper = node(b"mapper-usb0", &[("reg", &1u32.to_le_bytes())], &[]);
        let dart = node(b"dart-usb0", &[
            ("reg", &words(&[0x4_02f0_0000, 0xc000, 0x4_02f8_0000, 0xc000])),
            ("remap", &[0, 1, 0, 0]), ("vm-base", &0x100_0000_4000u64.to_le_bytes()),
        ], &[mapper]);
        let usb = node(b"usb-drd0", &[("reg", &words(&[0x4_0228_0000, 0x11800]))], &[]);
        let sart = node(b"sart-ans", &[("compatible", b"sart,coastguard\0"),
            ("sart-version", &3u32.to_le_bytes()), ("reg", &words(&[0x4_85c5_0000, 0xc000]))], &[]);
        let ans = node(b"ans", &[("reg", &words(&[0x4_8160_0000, 0x88000, 0, 0, 0, 0, 0x4_85cc_0000, 0x60000]))], &[]);
        let io = node(b"arm-io", &[("ranges", &[])], &[aic, wdt, usb, dart, ans, sart]);
        fs::write(&adt_path, node(b"device-tree", &[], &[chosen, io])).unwrap();
        run(&convert, &mut Vec::new()).unwrap();
        let bytes = fs::read(&dest).unwrap();
        let tree = DtbView::parse(&bytes).unwrap();
        assert_eq!(&bytes[20..24], &17u32.to_be_bytes());
        assert_eq!(tree.total_size(), bytes.len());
        assert_eq!(tree.memory_regions().as_slice(), [os]);
        let aic = tree.find_by_compatible("apple,aic3").unwrap();
        assert_eq!(aic.reg_by_name("core"), Some((0x3_8100_0000, 0x1cc000)));
        assert_eq!(aic.reg_by_name("event"), Some((0x3_8104_0000, 4)));
        let wdt = tree.find_by_compatible("apple,wdt").unwrap();
        assert_eq!(wdt.reg_by_name("wdt"), Some((0x3_882b_0000, 0x4000)));
        assert_eq!(wdt.reg_by_name("ap-deadline"), Some((0x3_882b_8008, 4)));
        assert_eq!(wdt.reg_by_name("ap-config"), Some((0x3_882b_802c, 4)));
        let usb = tree.find_by_compatible("makepad,apple-usb-drd").unwrap();
        assert_eq!(usb.reg_by_name("dwc3"), Some((0x4_0228_0000, 0x11800)));
        assert_eq!(usb.reg_by_name("dart"), Some((0x4_02f0_0000, 0xc000)));
        assert_eq!(usb.reg_by_name("dart-blk"), Some((0x4_02f8_0000, 0xc000)));
        assert_eq!(usb.prop("apple,dart-sid").unwrap().as_u32(), Some(1));
        assert_eq!(usb.prop("apple,dart-sid-mask").unwrap().as_u32(), Some(3));
        assert_eq!(usb.prop("apple,dart-vm-base").unwrap().as_u64(), Some(0x100_0000_4000));
        let nvme = tree.find_by_compatible("apple,nvme-ans2").unwrap();
        assert_eq!(nvme.reg_by_name("sart"), Some((0x4_85c5_0000, 0xc000)));
        assert_eq!(nvme.prop("apple,sart-version").unwrap().as_u32(), Some(3));
    }
}
