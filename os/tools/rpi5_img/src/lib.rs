#![forbid(unsafe_code)]
//! Host-side Raspberry Pi 5 media production. No vendor firmware ships with the tool.

pub mod config;
mod pack;
pub mod tryboot_ssh;

// Share the installer's portable FAT32 formatter without pulling in the UI.
#[path = "../../../../apps/makepados_installer/src/x86_esp_image.rs"]
pub mod x86_esp_image;
pub use x86_esp_image::scratch_dir;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    pub stage: &'static str,
    pub done: u64,
    pub total: u64,
    pub bytes: u64,
}

pub mod image;
mod prewarm;

use makepad_os_core::{
    abi::{VA_JIT_HOST_BASE, VA_JIT_HOST_END}, ota::MAX_JIT_IMAGE_BYTES,
    arm64::{ImageHeader, IMAGE_HEADER_LEN, IMAGE_FLAGS_4K_ANYWHERE},
    dtb::DtbView, elf::{ParsedElf64, EM_AARCH64},
};
use std::{fs, path::{Path, PathBuf}, process::Command};

struct StoreFile {
    key: String,
    path: PathBuf,
}

fn build_binary(repo: &Path, project: &str, name: &str, arch: &str, features: &str) -> Result<PathBuf, String> {
    let target = repo.join("target/rpi5").join(project);
    let status = Command::new("cargo").current_dir(repo.join("os").join(project))
        .args(["build", "--offline", "--release", "--bin", name, "--target", arch,
            "--no-default-features", "--features", features, "--target-dir"])
        .arg(&target).status().map_err(|e| format!("Cannot build {name}: {e}"))?;
    if !status.success() {
        return Err(format!("Building {name} failed ({status}). Check {features} and the {arch} toolchain or supply a prebuilt {name}."));
    }
    Ok(target.join(arch).join("release").join(name))
}

#[derive(Clone, Debug)]
pub struct Build {
    pub repo: PathBuf,
    /// A flat ARM64 Image or linked ELF. If absent, build board-rpi5.
    pub kernel: Option<PathBuf>,
    pub dtb: Option<PathBuf>,
    /// A matching MakepadOS ARM64 resident for the SD Store.
    pub jit_elf: Option<PathBuf>,
    pub stage1: Option<PathBuf>,
    pub recovery: bool,
    pub prewarm: bool,
    pub home_mib: u64,
}

impl Build {
    pub fn new(repo: PathBuf) -> Self {
        Self { repo, kernel: None, dtb: None, jit_elf: None, stage1: None, recovery: false, prewarm: true, home_mib: 128 }
    }

    fn prepare(&self, dir: &Path, progress: &mut dyn FnMut(Progress)) -> Result<Vec<StoreFile>, String> {
        let repo = self.repo.canonicalize().map_err(|e| format!("{}: {e}", self.repo.display()))?;
        if makepad_git::repository_paths(&repo).map_err(|e| e.to_string())?.is_none() {
            return Err("Choose the root of a trusted Makepad Git checkout.".into());
        }
        let step = |done, bytes| Progress { stage: "Build kernel", done, total: 1, bytes };
        progress(step(0, 0));
        let path = match &self.kernel {
            Some(path) => path.clone(),
            None => build_binary(&repo, "kernel", "makepados", "aarch64-unknown-none", "board-rpi5")?,
        };
        let kernel = arm_image(&path)?;
        let bytes = kernel.len() as u64;
        let resident_key = String::from_utf8_lossy(makepad_os_core::self_update::resident_key_for(&kernel)).into_owned();
        fs::write(dir.join("makepados.img"), kernel).map_err(|e| e.to_string())?;
        progress(step(1, bytes));
        let mut files = Vec::new();
        // A stock-DTB card boots through the Store. The kernel-only EEPROM
        // test and the single-partition SSH probe don't require a resident.
        if self.dtb.is_some() || self.jit_elf.is_some() {
            let step = |done, bytes| Progress { stage: "Prepare ARM64 resident", done, total: 1, bytes };
            progress(step(0, 0));
            let path = match &self.jit_elf {
                Some(path) => path.clone(),
                None => build_binary(&repo, "relax_host", "makepad-relax", "aarch64-unknown-linux-gnu", "relax")?,
            };
            let elf = read_input(&path)?;
            let parsed = ParsedElf64::parse_in_range(&elf, EM_AARCH64, VA_JIT_HOST_BASE, VA_JIT_HOST_END)
                .map_err(|e| format!("{}: invalid MakepadOS ARM64 resident ({e:?})", path.display()))?;
            if parsed.entry_va & 3 != 0 || elf.len() as u64 > MAX_JIT_IMAGE_BYTES {
                return Err("Invalid entry or size for the MakepadOS resident".into());
            }
            let path = dir.join("makepad-relax.elf");
            fs::write(&path, &elf).map_err(|e| e.to_string())?;
            files.push(StoreFile { key: resident_key, path });
            progress(step(1, elf.len() as u64));
        }
        pack::pack_repo(&repo, dir, progress)?;
        if self.prewarm { files.extend(prewarm::run(&repo, dir, progress)?); }
        Ok(files)
    }

    pub fn build_sd_image(&self, out: &Path, progress: &mut dyn FnMut(Progress)) -> Result<(), String> {
        check_output(out)?;
        if self.recovery && self.stage1.is_none() {
            return Err("Recovery requires a stage1.img.".into());
        }
        let dir = scratch_dir("pi5-image")?;
        let result = (|| {
            let dtb = self.dtb.is_some();
            let config = config::boot_config(self.recovery, dtb);
            let trial = config::boot_config(false, dtb);
            fs::write(dir.join("config.txt"), config).and_then(|_| fs::write(dir.join("tryboot.txt"), trial))
                .map_err(|e| e.to_string())?;
            let mut names = vec!["config.txt", "tryboot.txt", "makepados.img"];
            if let Some(path) = &self.dtb {
                let bytes = read_input(path)?;
                let valid = DtbView::parse(&bytes).ok().and_then(|tree| tree.root())
                    .is_some_and(|root| root.is_compatible("brcm,bcm2712") || root.is_compatible("raspberrypi,5-model-b"));
                if !valid { return Err(format!("{} is not a Pi 5 device tree", path.display())); }
                fs::write(dir.join(config::DTB), bytes).map_err(|e| e.to_string())?;
                names.push(config::DTB);
            }
            if let Some(path) = &self.stage1 {
                fs::write(dir.join("stage1.img"), arm_image(path)?).map_err(|e| e.to_string())?;
                names.push("stage1.img");
            }
            let files = self.prepare(&dir, progress)?;
            image::write(out, &dir, &names, &files, self.home_mib, progress)
        })();
        cleanup(&dir);
        result
    }

    pub fn stage_tryboot(&self, out: &Path, progress: &mut dyn FnMut(Progress)) -> Result<(), String> {
        check_output(out)?;
        if self.dtb.is_some() || self.jit_elf.is_some() || self.stage1.is_some() || self.recovery {
            return Err("SSH trials always use the Pi's existing device tree and makepados.img.".into());
        }
        x86_esp_image::create_private_dir(out)?;
        let result = (|| {
            let dir = out.canonicalize().map_err(|e| e.to_string())?;
            self.prepare(&dir, progress)?;
            let step = |done| Progress { stage: "Export tryboot kit", done, total: 1, bytes: 0 };
            progress(step(0));
            tryboot_ssh::stage(&dir)?;
            progress(step(1));
            Ok(())
        })();
        if result.is_err() { cleanup(out); }
        result
    }
}

fn cleanup(dir: &Path) {
    if let Err(e) = fs::remove_dir_all(dir) {
        eprintln!("Could not clean up {}: {e}", dir.display());
    }
}

fn check_output(out: &Path) -> Result<(), String> {
    x86_esp_image::refuse_device_path(out)?;
    if out.try_exists().map_err(|e| e.to_string())? {
        return Err(format!("{} exists. Choose a new output path.", out.display()));
    }
    Ok(())
}

fn read_input(path: &Path) -> Result<Vec<u8>, String> {
    let meta = fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() || meta.len() == 0 { return Err(format!("{}: expected a nonempty file", path.display())); }
    fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn arm_image(path: &Path) -> Result<Vec<u8>, String> {
    let input = read_input(path)?;
    let bytes = if input.starts_with(b"\x7fELF") {
        let elf = ParsedElf64::parse_in_range(&input, EM_AARCH64, 0, u64::MAX)
            .map_err(|e| format!("{}: invalid ARM64 ELF ({e:?})", path.display()))?;
        let base = elf.segments().iter().map(|s| s.vaddr).min().ok_or("Missing load segment")?;
        let mut flat = Vec::new();
        for seg in elf.segments().iter().filter(|s| s.filesz > 0) {
            let end = usize::try_from(seg.vaddr - base + seg.filesz).map_err(|_| "ARM64 Image too large")?;
            if end > flat.len() {
                flat.try_reserve_exact(end - flat.len()).map_err(|e| e.to_string())?;
                flat.resize(end, 0);
            }
            flat[end - seg.filesz as usize..end].copy_from_slice(&input[seg.offset as usize..][..seg.filesz as usize]);
        }
        flat
    } else { input };
    let hdr = ImageHeader::parse(&bytes).map_err(|_| format!("{}: missing ARM64 Image header", path.display()))?;
    let entry = hdr.branch_target();
    if !hdr.code0_is_branch() || entry < IMAGE_HEADER_LEN as i64 || entry as usize >= bytes.len()
        || hdr.text_offset != 0 || hdr.image_size < bytes.len() as u64 || hdr.flags != IMAGE_FLAGS_4K_ANYWHERE
    {
        return Err(format!("{}: expected a Pi 5 MakepadOS ARM64 Image with 4 KiB pages", path.display()));
    }
    Ok(bytes)
}
