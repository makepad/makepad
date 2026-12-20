#![forbid(unsafe_code)]
//! One on-disk format and one native VM session for the window and CLI.

use crate::x86_esp_image::{random_guid, refuse_device_path, scratch_dir};
use fs_exfat::image::{MakepadVolume, MpfsDevice};
use makepad_os_core::{
    abi::BootArch, hal::HalError, jit_cache_pack::{ArchiveError, JitCache, V2Reader},
    jit_manifest::{check_warm_pairing, ReleaseQualification, JIT_CACHE_BUDGET_DEFAULT, JIT_CACHE_COW_HEADROOM},
    lz4_boot, mkpos_img::{self, BootConfig, ImageVolume, Kernel, MkposImage, Slot},
    pool_wire::PoolError, store::{self, GitPackExtentHeader, STORE_BLOCK_SIZE},
};
use makepad_os_kvm::{
    cache::{read_cache, stage_vm_pool, vm_target, VmCache}, esp_image::encode_mkplz4, parse_arch, vm_runner::VmArch,
    ImageRun, KERNEL_ONLY, NO_INITRD, RUN_USAGE,
};
use makepad_shared_bytes::HostBuf;
use std::{
    fs::{self, File}, os::{fd::AsRawFd, unix::fs::{FileExt, MetadataExt}}, path::{Path, PathBuf},
    process::Command, sync::OnceLock,
};

const MAKE_USAGE: &str = "make-image --arch x86_64|aarch64 --kernel FILE [--kernel-sig FILE] [--uefi-loader FILE] [--app wm|dso] [--jit-elf FILE] [--std-bundle FILE] [--git-pack FILE] [--commercial-pack FILE] [--pool-v2] [--jit-cache FILE [--jit-codedb FILE] | --prewarm [--qualification FILE]] [--home-mib N] --out FILE.mkpos.img";
const INSPECT_USAGE: &str = "inspect-image <file.mkpos.img>";
const PREWARM_HELP: &str = "Build jit-prewarm with support for the requested cache format and set MAKEPAD_JIT_PREWARM to its path, or supply --jit-cache instead.";
static INTERACTIVE: OnceLock<ImageRun> = OnceLock::new();

pub(crate) fn interactive() -> Option<ImageRun> {
    INTERACTIVE.get().cloned()
}

#[derive(Debug)]
pub(crate) struct Build {
    pub arch: VmArch,
    pub app: String,
    pub kernel: PathBuf,
    pub signature: Option<PathBuf>,
    pub loader: Option<PathBuf>,
    pub jit: Option<PathBuf>,
    pub std: Option<PathBuf>,
    pub git: Option<PathBuf>,
    pub commercial: Option<PathBuf>,
    pub cache: Option<PathBuf>,
    pub codedb: Option<PathBuf>,
    pub prewarm: bool,
    pub pool_v2: bool,
    pub qualification: Option<PathBuf>,
    pub home_mib: usize,
    pub out: PathBuf,
}

impl Build {
    pub(crate) fn new(arch: VmArch, kernel: PathBuf, out: PathBuf) -> Self {
        Self {
            arch, kernel, out, app: "wm".into(), signature: None, loader: None, jit: None,
            std: None, git: None, commercial: None, cache: None, codedb: None, prewarm: false,
            pool_v2: false, qualification: None, home_mib: 128,
        }
    }

    fn target(&self) -> &'static str {
        vm_target(self.arch).tag()
    }

    fn validate(&self) -> Result<(), String> {
        if self.kernel.as_os_str().is_empty() || self.out.as_os_str().is_empty() {
            return Err("Choose a kernel and an image path.".into());
        }
        if !matches!(self.app.as_str(), "wm" | "dso") { return Err("--app must be wm or dso".into()); }
        if self.pool_v2 || self.prewarm {
            check_warm_pairing(vm_target(self.arch), &self.app).map_err(|_| "VM pools require --app wm")?;
            if self.pool_v2 && self.prewarm && self.qualification.is_none() {
                return Err("Strict pool prewarm requires --qualification FILE (observed MKPREL02).".into());
            }
        }
        if self.qualification.is_some() && !(self.pool_v2 && self.prewarm) {
            return Err("--qualification requires --pool-v2 --prewarm".into());
        }
        if self.prewarm && self.cache.is_some() { return Err("choose --jit-cache or --prewarm".into()); }
        if self.codedb.is_some() && self.cache.is_none() { return Err("--jit-codedb requires --jit-cache POOL".into()); }
        if self.prewarm && (self.jit.is_none() || self.git.is_none() || self.std.is_none()) {
            return Err("Prewarming requires --jit-elf, --std-bundle and --git-pack.".into());
        }
        Ok(())
    }

    fn prewarm(&self) -> Result<(HostBuf, JitCache), String> {
        let scratch = scratch_dir("prewarm")?;
        let out = scratch.join("jit-cache.pack");
        let codedb = scratch.join("codedb.pack");
        let run = || {
            let bin = std::env::var_os("MAKEPAD_JIT_PREWARM").unwrap_or_else(|| "jit-prewarm".into());
            let mut cmd = Command::new(bin);
            cmd.args(["--target", self.target(), "--app", &self.app, "--strict"])
                .arg("--jit-elf").arg(self.jit.as_ref().ok_or(PREWARM_HELP)?)
                .arg("--git-pack").arg(self.git.as_ref().ok_or(PREWARM_HELP)?)
                .arg("--std-bundle").arg(self.std.as_ref().ok_or(PREWARM_HELP)?);
            if let Some(path) = &self.qualification {
                cmd.arg("--qualification").arg(path);
            }
            if let Some(path) = &self.commercial { cmd.arg("--commercial-pack").arg(path); }
            let status = cmd.arg("--out").arg(&out).arg("--out-codedb").arg(&codedb).status()
                .map_err(|e| format!("Cannot run jit-prewarm ({e}). {PREWARM_HELP}"))?;
            if !status.success() { return Err(format!("jit-prewarm {status}. {PREWARM_HELP}")); }
            let VmCache::Pool(bytes) = VmCache::read(&out, self.arch)? else { return Err(PREWARM_HELP.into()); };
            Ok((bytes, read_cache(&codedb, self.arch)?))
        };
        let result = run();
        let _ = fs::remove_dir_all(scratch);
        result
    }

    fn cache_store(&self, boot_asset_bytes: usize) -> Result<Vec<u8>, String> {
        let strict = self.qualification.as_deref().map(|path| {
            ReleaseQualification::decode(&read(path)?).map_err(|e| format!("--qualification: {e}"))
        }).transpose()?;
        let (pool, codedb) = if self.prewarm {
            let (pool, codedb) = self.prewarm()?;
            (Some(pool), Some(codedb))
        } else {
            match self.cache.as_deref().map(|path| VmCache::read(path, self.arch)).transpose()? {
                Some(VmCache::Pool(bytes)) => (Some(bytes), self.codedb.as_deref().map(|p| read_cache(p, self.arch)).transpose()?),
                Some(VmCache::CodeDb(_)) if self.pool_v2 || self.codedb.is_some() => {
                    return Err("expected an MKPJCP02 pool for --jit-cache".into());
                }
                Some(VmCache::CodeDb(cache)) => (None, Some(cache)),
                None => (None, None),
            }
        };
        let payload = rounded_bytes(codedb.iter().flat_map(|db| db.iter().map(|(_, b)| b.len() as u64)))?;
        let Some(bytes) = pool else {
            return sized_store(payload, boot_asset_bytes, |image| match &codedb {
                Some(db) => mkpos_img::seed_cache_store(image, db).map_err(Into::into),
                None => mkpos_img::seed_cold_cache_store(image).map_err(Into::into),
            });
        };
        check_warm_pairing(vm_target(self.arch), &self.app).map_err(|_| "VM pools require --app wm")?;
        let reader = V2Reader::open(bytes.as_slice()).map_err(|e| e.to_string())?;
        if reader.head().total_len > bytes.len() as u64 { return Err("truncated pool archive".into()); }
        let pool_bytes = rounded_bytes(reader.entries().iter().map(|e| e.len))?;
        sized_store(payload.checked_add(pool_bytes).ok_or(SIZE_OVERFLOW)?, boot_asset_bytes, |image| {
            let mut work = vec![0; store::workspace_len((image.len() / STORE_BLOCK_SIZE) as u64)];
            let mut store = store::Store::format(image, &mut work)?;
            if let Some(db) = &codedb {
                for (key, value) in db.iter() { store.put_kv(key.as_bytes(), value)?; }
            }
            stage_vm_pool(&mut store, &bytes, self.arch, strict.as_ref()).map(drop)
        })
    }
}

const SIZE_OVERFLOW: &str = "cache store size overflow";

fn rounded_bytes(mut lengths: impl Iterator<Item = u64>) -> Result<usize, String> {
    lengths.try_fold(0usize, |total, len| {
        let rounded = usize::try_from(len).ok()?.checked_next_multiple_of(STORE_BLOCK_SIZE)?;
        total.checked_add(rounded)
    }).ok_or_else(|| SIZE_OVERFLOW.into())
}

fn store_size(payload: usize, assets: usize) -> Result<usize, String> {
    // The default is a floor. Allow for boot assets, 20% free space and COW.
    let required = payload.checked_add(assets).ok_or(SIZE_OVERFLOW)?;
    required.checked_add(required / 5).ok_or(SIZE_OVERFLOW)?
        .max(JIT_CACHE_BUDGET_DEFAULT as usize)
        .checked_add(JIT_CACHE_COW_HEADROOM as usize)
        .and_then(|n| n.checked_next_multiple_of(STORE_BLOCK_SIZE)).ok_or_else(|| SIZE_OVERFLOW.into())
}

fn sized_store(payload: usize, assets: usize, mut seed: impl FnMut(&mut [u8]) -> Result<(), ArchiveError>)
    -> Result<Vec<u8>, String>
{
    let mut size = store_size(payload, assets)?;
    loop {
        let mut image = zeroes(size)?;
        match seed(&mut image) {
            Ok(()) => return Ok(image),
            Err(ArchiveError::Store(HalError::NoSpace) | ArchiveError::Pool(PoolError::NoSpace)) => {
                size = size.checked_mul(2).ok_or(SIZE_OVERFLOW)?;
                eprintln!("Growing sparse JIT cache to {size} bytes");
            }
            Err(e) => return Err(format!("seeding JIT cache: {e}")),
        }
    }
}

fn zeroes(len: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(|e| e.to_string())?;
    bytes.resize(len, 0);
    Ok(bytes)
}

// The format reserves both source files even when installing just a kernel.
// Encode zero entries with real pack, index and extent checksums.
fn empty_git() -> Result<Vec<u8>, String> {
    fn sha1(bytes: &[u8]) -> [u8; 20] {
        let mut sha = makepad_git_oid::Sha1::new();
        sha.update(bytes);
        sha.finalize()
    }
    let hdr = GitPackExtentHeader::new([0; 20], [0; 20], 0, store::GIT_PACK_MIN_LEN,
        store::GIT_IDX_MIN_LEN, "").map_err(|e| format!("git header: {e:?}"))?;
    let mut data = vec![0; hdr.total_len().map_err(|e| format!("git extent: {e:?}"))? as usize];
    hdr.encode(&mut data).map_err(|e| format!("git header: {e:?}"))?;
    let pack = &mut data[hdr.pack_offset as usize..][..hdr.pack_len as usize];
    pack[..8].copy_from_slice(b"PACK\0\0\0\x02");
    let digest = sha1(&pack[..12]);
    pack[12..].copy_from_slice(&digest);
    let idx = &mut data[hdr.idx_offset as usize..];
    idx[..8].copy_from_slice(b"\xfftOc\0\0\0\x02");
    let trailer = idx.len() - 40;
    idx[trailer..trailer + 20].copy_from_slice(&digest);
    let checksum = sha1(&idx[..trailer + 20]);
    idx[trailer + 20..].copy_from_slice(&checksum);
    Ok(data)
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    let data = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if data.is_empty() { return Err(format!("{} is empty", path.display())); }
    Ok(data)
}

pub(crate) fn make_image(b: Build, progress: impl Fn(&'static str)) -> Result<Report, String> {
    b.validate()?;
    refuse_device_path(&b.out)?;
    if b.out.try_exists().map_err(|e| e.to_string())? {
        return Err("Image already exists. Choose a new output path or run the existing image.".into());
    }
    progress("Reading boot files");
    let kernel = read(&b.kernel)?;
    let signature = b.signature.as_deref().map(read).transpose()?;
    let signature = signature.as_deref().map(|s| s.try_into().map_err(|_| "kernel signature must be 64 bytes")).transpose()?;
    let loader = b.loader.as_deref().map(read).transpose()?;
    let (arch, boot_x64, boot_aa64) = match b.arch {
        VmArch::X86_64 => (BootArch::X86_64, loader.as_deref(), None),
        VmArch::Aarch64 => (BootArch::Aarch64, None, loader.as_deref()),
    };
    let mut std = match &b.std {
        Some(path) => read(path)?,
        None => vec![0; store::BUNDLE_HEADER_LEN],
    };
    if b.std.is_none() { store::bundle_encode(&[], &mut std).map_err(|e| format!("std bundle: {e:?}"))?; }
    let git = match &b.git { Some(path) => read(path)?, None => empty_git()? };
    let commercial = b.commercial.as_deref().map(read).transpose()?;
    progress("Packing the resident JIT");
    let jit = b.jit.as_deref().map(read).transpose()?;
    let jit = match jit {
        Some(data) if lz4_boot::is_mkplz4(&data) => {
            dho900_pkg::entries::unpack_mkplz4(&data, makepad_os_core::abi::VIRTIO_MMIO_BLK_PHYS)?;
            data
        }
        raw => encode_mkplz4(raw.as_deref().unwrap_or(NO_INITRD), lz4_boot::MKPLZ4_DEFAULT_BLOCK_SIZE, 1),
    };
    progress(if b.prewarm { "Prewarming the JIT" } else { "Preparing the JIT cache" });
    let boot_asset_bytes = rounded_bytes([std.len(), git.len(), commercial.as_ref().map_or(0, Vec::len),
        jit.len(), 16 << 20].into_iter().map(|n| n as u64))?;
    let cache = b.cache_store(boot_asset_bytes)?;
    progress("Formatting home.mpfs and writing sparse partitions");
    let mut home = zeroes(b.home_mib.checked_mul(1 << 20).ok_or("home size overflow")?)?;
    fs_mpfs::Mpfs::format(MpfsDevice(&mut home[..]), random_guid(), "home")
        .map_err(|e| format!("formatting home.mpfs: {e:?}"))?;
    let image = MkposImage {
        disk_guid: random_guid(), kernel: Kernel { bytes: &kernel, signature }, previous: None,
        config: BootConfig {
            arch, active_slot: Slot::A, default_app: &b.app, target_tag: b.target(),
            bootargs: if b.jit.is_none() { KERNEL_ONLY } else { "" }, next_picker: false,
        },
        jit_lz4: &jit, std_bundle: &std, git_pack: &git, commercial_pack: commercial.as_deref(),
        boot_x64, boot_aa64, cache_store: &cache, home_mpfs: &home,
    };
    let file = File::options().create_new(true).read(true).write(true).open(&b.out)
        .map_err(|e| format!("{}: {e}", b.out.display()))?;
    let build = || {
        file.try_lock().map_err(|e| format!("locking image: {e}"))?;
        // APFS fills small gaps on each extension, including the end of home.
        // Establish the exact sparse length before writing any partition.
        #[cfg(target_os = "macos")]
        {
            let len = mkpos_img::build_mkpos_image::<MakepadVolume>(&image, |_, _| Ok(()))
                .map_err(|e| format!("sizing image: {e:?}"))?;
            file.write_all_at(&[0], len - 1).and_then(|_| file.sync_data())
                .map_err(|e| format!("starting sparse file: {e}"))?;
        }
        let mut io_error = None;
        let len = mkpos_img::build_mkpos_image::<MakepadVolume>(&image, |offset, bytes| {
            file.write_all_at(bytes, offset).map_err(|e| { io_error = Some(e); HalError::Io })
        }).map_err(|e| io_error.map_or_else(|| format!("building image: {e:?}"), |io| io.to_string()))?;
        file.set_len(len).and_then(|_| file.sync_all()).map_err(|e| e.to_string())?;
        progress("Verifying GPT, exFAT, cache and home.mpfs");
        inspect_file(&file)
    };
    let result = build();
    if result.is_err() { let _ = fs::remove_file(&b.out); }
    result
}

#[derive(Debug)]
pub(crate) struct Report {
    pub logical: u64,
    pub allocated: u64,
    pub inventory: String,
}

impl Report {
    pub fn summary(&self) -> String {
        format!("{:.1} MiB on disk · {:.1} MiB logical · home.mpfs fsck passed",
            self.allocated as f64 / 1048576., self.logical as f64 / 1048576.)
    }
}

fn inspect_image(path: &Path) -> Result<Report, String> {
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    file.try_lock_shared().map_err(|e| format!("locking image: {e}"))?;
    inspect_file(&file)
}

fn inspect_file(file: &File) -> Result<Report, String> {
    use std::fmt::Write;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    let disk = HostBuf::map_fd_range(file.as_raw_fd(), 0, meta.len().try_into().map_err(|_| "image too large")?)
        .map_err(|e| format!("mapping image: {e}"))?;
    let info = mkpos_img::inspect_mkpos_image::<MakepadVolume>(&disk)
        .map_err(|e| format!("invalid GPT, exFAT or nested volume: {e:?}"))?;
    let check = fs_mpfs::fsck::check(&mut MpfsDevice(&disk[info.home]), true);
    if !check.clean() { return Err(format!("home.mpfs fsck failed: {check:?}")); }
    let mut inventory = format!("GPT {:?}, slot {:?}\n", info.arch, info.active_slot);
    for (name, range) in [("EFI FAT32", &info.esp), ("MAKEPADOS exFAT", &info.makepados)] {
        let _ = writeln!(inventory, "{name} LBA {}–{}", range.start / 512, range.end / 512 - 1);
    }
    match info.cache_state.pool {
        mkpos_img::PoolState::Cold if info.cache_state.legacy.is_none() => inventory.push_str("JIT cache: cold (no selector)\n"),
        mkpos_img::PoolState::Cold => inventory.push_str("JIT cache: legacy MKPJIT01\n"),
        mkpos_img::PoolState::Warm { current, .. } => {
            let _ = writeln!(inventory, "JIT cache: MKPJIT02 generation {} ({} packs, {} bytes)",
                current.tuple.generation, current.packs, current.bytes);
        }
    }
    let volume = &disk[info.makepados];
    for entry in MakepadVolume::inspect(volume).map_err(|e| format!("exFAT inventory: {e:?}"))? {
        let (offset, len) = entry.runs[0];
        let _ = writeln!(inventory, "{}  {len} bytes", entry.path);
        if entry.path == "/boot/makepados.toml" {
            inventory.push_str(&String::from_utf8_lossy(&volume[offset as usize..][..len as usize]));
        }
    }
    Ok(Report { logical: meta.len(), allocated: meta.blocks() * 512, inventory })
}

enum ImageCommand {
    Make(Build),
    Inspect(PathBuf),
    Run(ImageRun),
}

fn parse(args: &[String]) -> Result<ImageCommand, String> {
    match args.first().map(String::as_str) {
        Some("run-image") => return ImageRun::parse(&args[1..]).map(ImageCommand::Run),
        Some("inspect-image") => return match &args[1..] {
            [path] if !path.starts_with('-') && !path.is_empty() => Ok(ImageCommand::Inspect(path.into())),
            _ => Err(INSPECT_USAGE.into()),
        },
        Some("make-image") => {}
        _ => return Err(MAKE_USAGE.into()),
    }
    let mut b = Build::new(VmArch::X86_64, PathBuf::new(), PathBuf::new());
    let mut arch = None;
    let mut args = args[1..].iter().map(String::as_str);
    while let Some(flag) = args.next() {
        let mut value = || args.next().filter(|s| !s.is_empty() && !s.starts_with("--"))
            .ok_or_else(|| format!("{flag} needs a value"));
        match flag {
            "--arch" => arch = Some(parse_arch(value()?)?),
            "--app" => b.app = value()?.into(),
            "--kernel" => b.kernel = value()?.into(),
            "--kernel-sig" => b.signature = Some(value()?.into()),
            "--uefi-loader" => b.loader = Some(value()?.into()),
            "--out" => b.out = value()?.into(),
            "--jit-elf" => b.jit = Some(value()?.into()),
            "--std-bundle" => b.std = Some(value()?.into()),
            "--git-pack" => b.git = Some(value()?.into()),
            "--commercial-pack" => b.commercial = Some(value()?.into()),
            "--jit-cache" => b.cache = Some(value()?.into()),
            "--jit-codedb" => b.codedb = Some(value()?.into()),
            "--prewarm" => b.prewarm = true,
            "--pool-v2" => b.pool_v2 = true,
            "--qualification" => b.qualification = Some(value()?.into()),
            "--home-mib" => b.home_mib = value()?.parse().map_err(|_| "invalid --home-mib")?,
            _ => return Err(format!("unknown option {flag}\n{MAKE_USAGE}")),
        }
    }
    b.arch = arch.ok_or(MAKE_USAGE)?;
    b.validate()?;
    Ok(ImageCommand::Make(b))
}

pub fn command_line(args: &[String]) -> Option<i32> {
    let usage = match args.first()?.as_str() {
        "make-image" => MAKE_USAGE,
        "run-image" => RUN_USAGE,
        "inspect-image" => INSPECT_USAGE,
        _ => return None,
    };
    if args.get(1).map(String::as_str) == Some("--help") {
        println!("{usage}");
        return Some(0);
    }
    let result = match parse(args) {
        Err(e) => { eprintln!("{e}"); return Some(2); }
        Ok(ImageCommand::Make(b)) => make_image(b, |msg| eprintln!("{msg}…")),
        Ok(ImageCommand::Inspect(path)) => inspect_image(&path),
        Ok(ImageCommand::Run(run)) if !run.config.headless => {
            let _ = INTERACTIVE.set(run);
            return None;
        }
        Ok(ImageCommand::Run(run)) => return Some(exit_code(run.headless())),
    };
    Some(exit_code(result.map(|report| println!("{}{}", report.inventory, report.summary()))))
}

fn exit_code(result: Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => { eprintln!("{e}"); 1 }
    }
}

use makepad_os_kvm::vm_runner::{BootMetrics, DisplaySurface, InputSink, SerialSink};

/// Only nonblocking handles cross to the window. Session teardown, including
/// the VM's joining Drop implementation and disk flush, stays on the worker.
pub(crate) struct Console {
    pub display: DisplaySurface,
    pub input: InputSink,
    pub serial: SerialSink,
}

pub(crate) fn run_image(run: ImageRun, stop: std::sync::mpsc::Receiver<()>, ready: impl FnOnce(Console))
    -> Result<BootMetrics, String>
{
    use std::sync::mpsc::RecvTimeoutError;
    let (session, log) = run.start().map_err(|why| {
        if cfg!(target_os = "macos") && why.contains("com.apple.security.hypervisor") {
            "Sign the installer with codesign --force --sign - --entitlements apps/makepados_installer/entitlements.plist <installer>".into()
        } else { why }
    })?;
    ready(Console { display: session.display.clone(), input: session.input.clone(), serial: session.serial.clone() });
    while !session.is_finished() {
        match stop.recv_timeout(std::time::Duration::from_millis(100)) {
            Err(RecvTimeoutError::Timeout) => continue,
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                session.stop();
                break;
            }
        }
    }
    makepad_os_kvm::finish_image(session, log)
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::{
        jit_cache_pack::{TableWriter, CODEDB_DIR},
        store::{workspace_len, BlockDevice, Store},
    };
    use makepad_os_kvm::vm_runner::image_loader::BootImage;

    fn args(line: &str) -> Vec<String> { line.split_whitespace().map(String::from).collect() }

    #[test]
    fn image_arguments_preserve_both_modes_and_reject_ambiguous_jobs() {
        let ImageCommand::Make(b) = parse(&args("make-image --kernel k --arch x86_64 --app wm --jit-elf elf --std-bundle std --git-pack git --commercial-pack other --prewarm --out disk.mkpos.img")).unwrap() else { panic!() };
        assert_eq!((b.arch, b.app.as_str(), b.prewarm), (VmArch::X86_64, "wm", true));
        assert_eq!(b.commercial.unwrap(), Path::new("other"));
        let ImageCommand::Inspect(path) = parse(&args("inspect-image f.mkpos.img")).unwrap() else { panic!() };
        assert_eq!(path, Path::new("f.mkpos.img"));
        let ImageCommand::Run(live) = parse(&args("run-image f.mkpos.img")).unwrap() else { panic!() };
        assert!(!live.config.headless);
        let ImageCommand::Run(run) = parse(&args("run-image file --arch aarch64 --cpus 4 --mem-mb 512 --headless --timeout 21 --expect-boot-secs 6 --expect-zero-misses --serial-log log")).unwrap() else { panic!() };
        let c = run.config;
        assert_eq!((c.arch, c.cpus, c.mem_mb, c.timeout_secs), (VmArch::Aarch64, 4, 512, 21));
        assert!(c.headless && c.expect_zero_misses);
        assert_eq!(c.expect_boot_secs, Some(6));
        assert_eq!(run.serial_log.unwrap(), Path::new("log"));
        for bad in ["make-image --arch arm --kernel k --out o", "make-image --arch aarch64 --out o",
            "make-image --arch x86_64 --kernel k --out o --prewarm --jit-cache pack",
            "make-image --arch x86_64 --kernel k --out o --jit-codedb db",
            "make-image --arch x86_64 --kernel k --out o --app dso --prewarm --jit-elf elf --git-pack git --std-bundle std",
            "make-image --kernel k --out o", "inspect-image one two", "run-image file --cpus 0",
            "run-image file --timeout", "run-image file --expect-boot-secs nan", "run-image --headless"]
        {
            assert_eq!(command_line(&args(bad)), Some(2), "{bad}");
        }
        assert_eq!(command_line(&args("--simulate")), None);
    }

    #[test]
    fn boot_deadline_and_zero_misses_have_failure_exit_codes() {
        let mut metrics = BootMetrics::default();
        let verdict = |m: &BootMetrics| exit_code(m.check(Some(6), true));
        assert_ne!(verdict(&metrics), 0);
        metrics.observe("[boot-prof] jit-phases: pool_link=53ms total=6000ms");
        metrics.observe("[boot-prof] jit-warm: compiled=0 demand_compiles=0");
        assert_ne!(verdict(&metrics), 0);
        let hit = "relax-pool-launch v1 hit gen=9 required=2 linked=2 missing=0 compiled=0 demand=0 urgent=0 front=ready first_present_us=6000000 elapsed_us=6000000";
        metrics.observe(hit);
        assert_eq!(verdict(&metrics), 0);
        metrics.observe(&hit.replace("6000000", "6000001"));
        assert_ne!(verdict(&metrics), 0);
        metrics.observe(hit);
        metrics.observe("[jit-boot] makepad-wm: front requested (Some(Slot(1)))");
        assert_ne!(verdict(&metrics), 0);
        assert_eq!(exit_code(metrics.check(Some(6), false)), 0);
    }

    #[test]
    fn pool_prewarm_requires_wm_and_a_receipt_and_sizes_without_a_budget_cap() {
        let make = "make-image --kernel k --arch x86_64 --out o --pool-v2";
        let strict = format!("{make} --prewarm --jit-elf elf --git-pack git --std-bundle std");
        let qualified = format!("{strict} --qualification receipt");
        let ImageCommand::Make(b) = parse(&args(&qualified)).unwrap() else { panic!() };
        assert!(b.prewarm && b.pool_v2);
        assert_eq!(b.qualification.as_deref(), Some(Path::new("receipt")));
        for bad in [strict, format!("{qualified} --app dso"), format!("{make} --app dso"),
            format!("{make} --qualification receipt"), qualified.replace("--pool-v2", "")] {
            assert!(parse(&args(&bad)).is_err(), "{bad}");
        }
        let payload = rounded_bytes([1, 1 << 30].into_iter()).unwrap();
        assert_eq!(payload, (1 << 30) + STORE_BLOCK_SIZE);
        let size = store_size(payload, 16 << 20).unwrap();
        assert!(size > payload + (16 << 20) && size % STORE_BLOCK_SIZE == 0);
        assert!(rounded_bytes([u64::MAX].into_iter()).is_err());
        assert!(store_size(usize::MAX, 1).is_err());
        assert!(store_size(0, usize::MAX).is_err());
    }

    #[test]
    fn cold_pool_image_has_boot_sources_and_no_legacy_manifest_or_selector() {
        let dir = scratch_dir("vm-cold").unwrap();
        let mut b = Build::new(VmArch::Aarch64, dir.join("kernel"), dir.join("cold.mkpos.img"));
        b.pool_v2 = true;
        b.home_mib = 4;
        let elf = dho900_pkg::entries::test_elf(&[0x55; 512]);
        fs::write(&b.kernel, &elf).unwrap();
        b.jit = Some(b.kernel.clone());
        let image = b.out.clone();
        let report = make_image(b, |_| {}).unwrap();
        assert!(report.inventory.contains("JIT cache: cold (no selector)"));
        let boot = BootImage::open(&image, VmArch::Aarch64, 4 << 20).unwrap();
        assert_eq!(boot.jit, elf);
        assert_eq!(boot.app.as_deref(), Some("wm"));
        let bytes = HostBuf::from_file_mmap_or_read(&image).unwrap();
        let info = mkpos_img::inspect_mkpos_image::<MakepadVolume>(&bytes).unwrap();
        assert_eq!(info.cache_state, mkpos_img::CacheState { legacy: None, pool: mkpos_img::PoolState::Cold });
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pool_log_exit_codes_prefer_explicit_zero_and_preserve_failures() {
        let hit = "relax-pool-launch v1 hit gen=9 required=2 linked=2 missing=0 compiled=0 demand=0 urgent=0 front=ready first_present_us=0 elapsed_us=0";
        let mut metrics = BootMetrics::default();
        metrics.observe(hit);
        assert_eq!(exit_code(metrics.check(Some(0), true)), 0);
        for (from, to) in [("hit", "miss=cold-store"), ("gen=9", "gen=0"), ("linked=2", "linked=1"),
            ("missing=0", "missing=1"), ("compiled=0", "compiled=1"), ("demand=0", "demand=1"),
            ("urgent=0", "urgent=1"), ("ready", "failed"), ("v1", "v2"), (" elapsed_us=0", "")] {
            let mut mixed = metrics.clone();
            mixed.observe(&hit.replace(from, to));
            mixed.observe("[boot-prof] jit-phases: pool_link=0ms total=0ms");
            mixed.observe("[boot-prof] jit-warm: compiled=0 demand_compiles=0");
            mixed.observe("[jit-boot] makepad-wm: background hydration complete in 0 ms");
            mixed.observe(hit);
            assert_eq!(exit_code(mixed.check(Some(6), true)), 1, "{to}");
        }
    }

    #[test]
    fn image_roundtrip_verifies_volumes_sparse_size_and_codedb() {
        let dir = scratch_dir("vm-roundtrip").unwrap();
        let image = dir.join("test.mkpos.img");
        let kernel = dir.join("kernel");
        let jit = dir.join("host.elf");
        let cache = dir.join("jit-cache.pack");
        let sig = dir.join("kernel.sig");
        let elf = dho900_pkg::entries::test_elf(&[0x55; 512]);
        fs::write(&kernel, &elf).unwrap();
        fs::write(&jit, &elf).unwrap();
        fs::write(&sig, [4; 64]).unwrap();
        let key = format!("{CODEDB_DIR}{}/root", "ab".repeat(32));
        let root = [3u8; 128];
        let mut table = TableWriter::default();
        table.push(&key, &root).unwrap();
        fs::write(&cache, encode_mkplz4(&table.finish().unwrap(), 0, 1)).unwrap();
        let mut make = args("make-image --arch aarch64 --home-mib 4");
        for (flag, path) in [("--kernel", &kernel), ("--kernel-sig", &sig), ("--jit-elf", &jit), ("--jit-cache", &cache), ("--out", &image)] {
            make.push(flag.into());
            make.push(path.to_str().unwrap().into());
        }
        assert_eq!(command_line(&make), Some(0));
        assert_eq!(command_line(&make), Some(1), "never overwrite an existing home");
        assert_eq!(command_line(&["inspect-image".into(), image.to_str().unwrap().into()]), Some(0));
        let report = inspect_image(&image).unwrap();
        for token in ["EFI FAT32", "MAKEPADOS exFAT", "/boot/makepados.toml", "default_app = \"wm\"",
            "/boot/kernel-aarch64 ", "/boot/kernel-aarch64.sig", "/images/cache-aarch64-linux-lse.mkpcache",
            "/images/home.mpfs", "/boot/std.bundle", "/boot/git.pack"]
        {
            assert!(report.inventory.contains(token), "missing {token}");
        }
        assert!(report.summary().contains("home.mpfs fsck passed"));
        assert!(report.allocated <= 2 << 20 && report.logical > report.allocated, "{report:?}");
        let boot = BootImage::open(&image, VmArch::Aarch64, 4 << 20).unwrap();
        assert_eq!(boot.kernel, elf);
        assert_eq!(boot.jit, elf);
        assert!(BootImage::open(&image, VmArch::X86_64, 4 << 20).is_err());
        {
            let bytes = HostBuf::from_file_mmap_or_read(&image).unwrap();
            let info = mkpos_img::inspect_mkpos_image::<MakepadVolume>(&bytes).unwrap();
            let store = &bytes[info.cache];
            let mut work = vec![0; workspace_len(store.block_count())];
            let mut store = Store::mount(store, &mut work).unwrap();
            assert_eq!(info.cache_state, mkpos_img::CacheState { legacy: None, pool: mkpos_img::PoolState::Cold });
            let mut got = vec![0; root.len()];
            store.get_kv(key.as_bytes(), &mut got).unwrap();
            assert_eq!(got, root);
        }
        let file = boot.disk.unwrap();
        file.write_all_at(&[0], 510).unwrap();
        assert!(inspect_image(&image).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
