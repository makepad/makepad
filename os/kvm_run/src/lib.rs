//! Shared command-line and session setup for the native image runners.
#![forbid(unsafe_code)]

pub mod esp_image;
pub mod cache;
pub use makepad_os_vm_runner as vm_runner;

use std::{fs::File, io::Write, path::PathBuf};
use vm_runner::{image_loader::BootImage, BootMetrics, ExpectLaunch, VmArch, VmRunConfig, VmSession};

pub const RUN_USAGE: &str = "run-image <file.mkpos.img> [--arch x86_64|aarch64] [--cpus N] [--mem-mb N] [--headless] [--timeout SECS] [--expect-boot-secs SECS] [--expect-warm | --expect-zero-misses] [--serial-log FILE]";

pub fn parse_arch(s: &str) -> Result<VmArch, String> {
    match s {
        "x86_64" => Ok(VmArch::X86_64),
        "aarch64" => Ok(VmArch::Aarch64),
        _ => Err(format!("expected x86_64 or aarch64, got {s}")),
    }
}

#[derive(Clone, Debug)]
pub struct ImageRun {
    pub config: VmRunConfig,
    pub serial_log: Option<PathBuf>,
}

impl ImageRun {
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut args = args.iter().map(String::as_str);
        let path = args.next().filter(|s| !s.is_empty() && !s.starts_with('-')).ok_or(RUN_USAGE)?;
        let mut config = VmRunConfig { image_path: path.into(), ..Default::default() };
        let mut serial_log = None;
        while let Some(flag) = args.next() {
            let mut value = || args.next().filter(|s| !s.is_empty() && !s.starts_with("--"))
                .ok_or_else(|| format!("{flag} needs a value"));
            let invalid = |_| format!("invalid number for {flag}");
            match flag {
                "--arch" => config.arch = parse_arch(value()?)?,
                "--cpus" => config.cpus = value()?.parse().map_err(invalid)?,
                "--mem-mb" => config.mem_mb = value()?.parse().map_err(invalid)?,
                "--headless" => config.headless = true,
                "--timeout" => config.timeout_secs = value()?.parse().map_err(invalid)?,
                "--expect-boot-secs" => config.expect_boot_secs = Some(value()?.parse().map_err(invalid)?),
                // (the stricter one holds if both are given)
                "--expect-warm" => config.expect_launch = config.expect_launch.max(ExpectLaunch::Stored),
                "--expect-zero-misses" => config.expect_launch = ExpectLaunch::Strict,
                "--serial-log" => serial_log = Some(PathBuf::from(value()?)),
                _ => return Err(format!("unknown option {flag}\n{RUN_USAGE}")),
            }
        }
        if !(1..=64).contains(&config.cpus) || config.mem_mb == 0 {
            return Err("use --cpus 1..=64 and a positive --mem-mb".into());
        }
        // Assertions must always produce a process verdict.
        config.headless |= config.expect_boot_secs.is_some() || config.expect_launch != ExpectLaunch::Any;
        Ok(Self { config, serial_log })
    }

    pub fn start(self) -> Result<(VmSession, Option<File>), String> {
        let log = self.serial_log.map(|path| File::create_new(&path)
            .map_err(|e| format!("serial log {}: {e}", path.display()))).transpose()?;
        Ok((start_image(self.config)?, log))
    }

    pub fn headless(mut self) -> Result<(), String> {
        self.config.headless = true;
        if self.config.timeout_secs == 0 { self.config.timeout_secs = 30; }
        let (session, log) = self.start()?;
        let serial = session.serial.clone();
        let verdict = finish_image(session, log);
        std::io::stdout().write_all(&serial.bytes()).map_err(|e| e.to_string())?;
        println!("{:?}", verdict?);
        Ok(())
    }
}

/// Preserve diagnostic output even when a deadline or an assertion failed.
pub fn finish_image(session: VmSession, log: Option<File>) -> Result<BootMetrics, String> {
    let serial = session.serial.clone();
    let result = session.wait();
    if let Some(mut log) = log {
        log.write_all(&serial.bytes()).map_err(|e| format!("serial log: {e}"))?;
    }
    result
}

// The unified format requires a nonempty compressed entry even on a kernel-only
// disk. Only this explicit pair denotes an absent initrd, never a malformed ELF.
pub const NO_INITRD: &[u8] = b"MakepadOS kernel only\n";
pub const KERNEL_ONLY: &str = "makepados.kernel-only";

pub fn start_image(config: VmRunConfig) -> Result<VmSession, String> {
    if config.arch != VmRunConfig::default().arch {
        return Err("a native VM requires the same architecture as the host".into());
    }
    if !(1..=64).contains(&config.cpus) { return Err("invalid vCPU count".into()); }
    let bytes = config.mem_mb.checked_mul(1 << 20).ok_or("guest RAM size overflow")?;
    let mut image = BootImage::open(&config.image_path, config.arch, bytes)?;
    let disk = image.disk.as_ref().ok_or("missing disk")?;
    disk.try_lock().map_err(|e| format!("locking VM disk: {e}"))?;
    let kernel_only = image.bootargs == KERNEL_ONLY;
    if kernel_only {
        if image.jit != NO_INITRD { return Err("inconsistent kernel-only image".into()); }
        image.jit.clear();
        image.bootargs.clear();
    }
    // The x86 self-test formats the entire VirtIO device before it starts
    // even an optional JIT. Its verdict string is present in stripped ELFs too.
    const SELFTEST: &[u8] = b"MAKEPADOS_SLICE0_PASS: cpus=";
    if config.arch == VmArch::X86_64 && (kernel_only || image.kernel.windows(SELFTEST.len()).any(|s| s == SELFTEST)) {
        let size = disk.metadata().map_err(|e| e.to_string())?.len();
        let path = std::env::temp_dir().join(format!("makepados-selftest-{}", std::process::id()));
        let scratch = File::options().create_new(true).read(true).write(true).open(&path)
            .map_err(|e| format!("self-test disk: {e}"))?;
        std::fs::remove_file(path).and_then(|_| scratch.set_len(size)).map_err(|e| e.to_string())?;
        eprintln!("Using a disposable VirtIO disk for x86 kernel testing.");
        image.disk = Some(scratch);
    }
    #[cfg(target_os = "linux")]
    let backend = vm_runner::kvm_linux::Kvm::new(config.cpus)?;
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let backend = vm_runner::hvf_macos::Hvf::new(config.cpus)?;
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    return VmSession::with_backend(config, image, backend);
    #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
    Err("native VMs require Linux KVM or Apple Silicon macOS".into())
}
