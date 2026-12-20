//! The driver manager: source drivers from the store, matched to this machine's hardware,
//! verified against the trust gate and safe-Rust sandbox policy, compiled ahead of time at O3,
//! and kept in the running unit for this boot.
//!
//! At boot (`DriverManager::boot`):
//! 1. the hardware inventory: the kernel's PCI functions, the framebuffer, the network card and
//!    the platform roles (`boot_diag` always, `pci_bus` with PCI functions present);
//! 2. the catalog: every `/drivers/<name>/driver.toml` in the store, parsed; a driver whose rules
//!    name no present hardware is skipped and none of its source is read;
//! 3. the trust gate (`verify_driver_trust`) over each matched driver's tree digest AND the
//!    safe-Rust sandbox gate (`verify_driver_safety`, defaulting to `SandboxPolicy::EnforceSafe`),
//!    before the compiler sees a token of it;
//! 4. one program: Relax's std, `makepados_driver_api` and the matched boot drivers (verified
//!    by Relax's `verify_crate_sandbox` when in safe-Rust sandbox mode);
//! 5. compile the drivers' reachable slots in RAM at O3 (`precompile_o3_from`), then run their probes.
//!
//! A device that appears later (`on_device_appeared` / `on_usb_device_appeared`) gets the
//! hotplug driver that matches it: the trust and safe-sandbox gates (USB drivers are ALWAYS
//! strictly sandboxed in 100% safe Rust), then the crate loaded into the running unit
//! (`load_sandboxed_driver_crate` by default), compiled ahead at O3 and probed. `unload_driver` runs its
//! remove entry, retires its host capability handles, and takes its code out.

use crate::driver_pal;
use crate::ensure;
use fs_common::FsKind;
use makepad_os_core::abi::KernelPalTable;
use makepad_os_core::driver::{
    compute_driver_tree_digest, parse_driver_manifest, scan_safe_rust_source, verify_driver_safety,
    verify_driver_trust, DriverExecutionMode, DriverManifest, HardwareInventory, HardwareMatch,
    SandboxPolicy, SourceSafetyError, TrustError, TrustPolicy, TrustVerdict, UsbDeviceIdent,
};
use makepad_os_core::drv::UsbDeviceCap;
use makepad_os_core::pci::PciDeviceDesc;
#[cfg(target_arch = "x86_64")]
use makepad_os_std_shim as shim;
use relax_compiler::jit::{self, FnKey, PrecompileO3Report, Unit};
use relax_compiler::modules::{self, TrustedModuleHandle};
use relax_compiler::owner;
use relax_compiler::program::{DefId, Program};
use relax_compiler::tcx::Tcx;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

/// The store folder of the source drivers.
pub const DRIVERS_ROOT: &str = "/drivers";
/// The driver API crate's root, compiled with the drivers.
pub const DRIVER_API_ROOT: &str = "/drivers/makepados_driver_api/src/lib.rs";
const DRIVER_API: &str = "makepados_driver_api";
/// Lazy-loaded safe-Rust filesystem support crates (compiled on first USB FS mount).
#[allow(dead_code)]
pub const FS_COMMON_DIR: &str = "/drivers/fs_common";
#[allow(dead_code)]
pub const FS_COMMON_ROOT: &str = "/drivers/fs_common/src/lib.rs";
#[allow(dead_code)]
pub const FS_API_ROOT: &str = "/drivers/makepados_fs_api/src/lib.rs";
#[allow(dead_code)]
const FS_COMMON: &str = "fs_common";
#[allow(dead_code)]
const FS_API: &str = "makepados_fs_api";

/// One driver of the catalog: its manifest as written and as parsed.
#[derive(Clone)]
pub struct CatalogEntry {
    pub dir: String,
    pub raw: Vec<u8>,
    pub manifest: DriverManifest,
}

/// Why a driver did not load.
#[derive(Debug)]
pub enum LoadError {
    /// No driver of the catalog is for the device.
    NoDriver,
    /// The trust gate refused it: nothing of it was parsed.
    Untrusted(String, TrustError),
    /// The safe-Rust sandbox gate refused it (`unsafe` / forbidden construct).
    UnsafeForbidden(String, SourceSafetyError),
    /// Its source does not compile.
    Compile(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::NoDriver => write!(f, "no driver of the catalog is for the device"),
            LoadError::Untrusted(name, e) => write!(f, "{name} refused by the trust gate: {e}"),
            LoadError::UnsafeForbidden(name, e) => write!(f, "{name} refused by the safe-Rust sandbox gate: {e}"),
            LoadError::Compile(e) => write!(f, "{e}"),
        }
    }
}

/// A driver that is loaded.
struct Loaded {
    name: String,
    krate: u32,
    caps: Vec<makepad_os_core::driver::DriverCap>,
    probe: u32,
    remove: Option<u32>,
    /// A hotplug driver's handle (a boot driver is part of the program).
    handle: Option<TrustedModuleHandle>,
}

/// What a boot did.
#[derive(Clone, Debug, Default)]
pub struct BootReport {
    pub matched: Vec<String>,
    pub skipped_absent: Vec<String>,
    pub refused: Vec<String>,
    pub precompile: PrecompileO3Report,
    pub load_ms: u128,
    pub precompile_ms: u128,
    pub probes: Vec<(String, u64)>,
}

/// What a hotplug did.
#[derive(Clone, Debug, Default)]
pub struct HotplugReport {
    pub name: String,
    pub krate: u32,
    pub verdict: String,
    pub load_ms: u128,
    pub precompile: PrecompileO3Report,
    pub precompile_ms: u128,
    pub probe: u64,
}

pub struct DriverManager {
    unit: Box<Unit>,
    catalog: Vec<CatalogEntry>,
    loaded: Vec<Loaded>,
    policy: TrustPolicy,
    sandbox: SandboxPolicy,
    #[allow(dead_code)]
    fs_common_handle: Option<TrustedModuleHandle>,
    #[allow(dead_code)]
    fs_api_handle: Option<TrustedModuleHandle>,
    fs_dispatch_entry: Option<u64>,
}

/// The signature check of this image: no signing key is provisioned yet, so a signature never
/// verifies (a signed driver is refused under every policy rather than run unchecked).
fn verify_signature(_key_id: &str, _digest: &[u8; 32], _signature: &[u8]) -> bool {
    false
}

/// What the compiler needs of the image before a unit is made.
fn prepare_compiler() {
    std::env::set_var("RELAX_STD", "/std");
    std::env::set_var("HOME", "/tmp");
    std::env::set_var("RELAX_CACHE_DIR", "/tmp/relax");
    relax_compiler::pmhost::install();
    jit::CHECK_FIRST.store(false, Ordering::Relaxed);
}

/// The hardware of this machine as the kernel's table shows it.
pub fn probe_inventory(pal: &KernelPalTable) -> HardwareInventory {
    let mut inv = HardwareInventory::default();
    let count = (pal.pci_device_count)();
    for index in 0..count {
        let mut d = PciDeviceDesc::default();
        if (pal.pci_device_info)(index, &mut d) == 0 {
            inv.pci.push(d);
        }
    }
    inv.roles.push("boot_diag".to_string());
    if !inv.pci.is_empty() {
        inv.roles.push("pci_bus".to_string());
    }
    inv.usb = crate::usb_bridge::usb_devices().into_iter().map(|d| UsbDeviceIdent {
        vendor: d.vendor,
        product: d.product,
        class: d.class,
        ..Default::default()
    }).collect();
    if !inv.usb.is_empty() {
        inv.roles.push("usb".to_string());
    }
    if pal.fb.present == 1 {
        inv.roles.push("framebuffer".to_string());
    }
    let mut mac = [0u8; 6];
    if (pal.net_mac)(mac.as_mut_ptr()) == 0 {
        inv.roles.push("net".to_string());
    }
    inv
}

/// Every driver of the store's catalog whose manifest parses; the ones that do not, with why.
pub fn scan_catalog() -> (Vec<CatalogEntry>, Vec<String>) {
    let mut catalog = Vec::new();
    let mut errors = Vec::new();
    let Ok(entries) = std::fs::read_dir(DRIVERS_ROOT) else { return (catalog, errors) };
    let mut dirs: Vec<String> = entries.filter_map(|e| e.ok()).filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| format!("{DRIVERS_ROOT}/{}", e.file_name().to_string_lossy())).collect();
    dirs.sort();
    for dir in dirs {
        let toml = format!("{dir}/driver.toml");
        let Ok(raw) = std::fs::read(&toml) else { continue }; // a crate the drivers use, no driver
        match std::str::from_utf8(&raw).map_err(|_| "not UTF-8".to_string()).and_then(|text| parse_driver_manifest(text, &dir).map_err(|e| e.to_string())) {
            Ok(manifest) => catalog.push(CatalogEntry { dir, raw, manifest }),
            Err(e) => errors.push(format!("{toml}: {e}")),
        }
    }
    (catalog, errors)
}

/// The files of a driver's folder but its manifest (path relative to the folder, bytes).
fn driver_files(dir: &Path) -> Result<Vec<(String, Vec<u8>)>, String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) -> Result<(), String> {
        for entry in std::fs::read_dir(dir).map_err(|e| format!("cannot list {}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| format!("cannot list {}: {e}", dir.display()))?;
            let path = entry.path();
            if entry.file_type().map_err(|e| format!("{}: {e}", path.display()))?.is_dir() {
                walk(root, &path, out)?;
            } else {
                let rel = path.strip_prefix(root).ok().and_then(Path::to_str).ok_or_else(|| format!("{} is not under {}", path.display(), root.display()))?.to_string();
                if rel != "driver.toml" {
                    out.push((rel, std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?));
                }
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out)?;
    Ok(out)
}

/// The trust gate for one driver under `policy`: its tree digest, then its signature.
pub fn check_trust(entry: &CatalogEntry, policy: TrustPolicy) -> Result<TrustVerdict, LoadError> {
    // An unsigned driver under RequireSigned is refused before its source is even read.
    if policy == TrustPolicy::RequireSigned && entry.manifest.signature_hex.is_none() {
        return Err(LoadError::Untrusted(entry.manifest.name.clone(), TrustError::UnsignedDriverRefused));
    }
    let files = driver_files(Path::new(&entry.dir)).map_err(LoadError::Compile)?;
    let refs: Vec<(&str, &[u8])> = files.iter().map(|(p, b)| (p.as_str(), b.as_slice())).collect();
    let digest = compute_driver_tree_digest(&entry.raw, &refs);
    verify_driver_trust(policy, &entry.manifest, &digest, &verify_signature).map_err(|e| LoadError::Untrusted(entry.manifest.name.clone(), e))
}

/// The safe-Rust sandbox gate for one driver under `sandbox`: enforces `#![forbid(unsafe_code)]`
/// semantics (zero `unsafe` blocks/fns/impls/extern/raw pointers) before the compiler sees a
/// token. USB drivers are ALWAYS strictly sandboxed regardless of `sandbox`.
pub fn check_safety(entry: &CatalogEntry, sandbox: SandboxPolicy) -> Result<DriverExecutionMode, LoadError> {
    let files = driver_files(Path::new(&entry.dir)).map_err(LoadError::Compile)?;
    let refs: Vec<(&str, &[u8])> = files.iter().map(|(p, b)| (p.as_str(), b.as_slice())).collect();
    verify_driver_safety(sandbox, &entry.manifest, &refs).map_err(|e| LoadError::UnsafeForbidden(entry.manifest.name.clone(), e))
}

fn verdict_text(v: &TrustVerdict) -> String {
    match v {
        TrustVerdict::Signed { key_id } => format!("signed by {key_id}"),
        TrustVerdict::UnsignedDevAllowed => "unsigned, allowed in development".to_string(),
    }
}

/// The definition `name` at the root of crate `krate`.
fn def_in(prog: &Program, krate: u32, name: &str) -> Option<DefId> {
    (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| prog.def(d).krate == krate && prog.name(d) == name)
}

impl DriverManager {
    pub fn unit_ptr(&mut self) -> *mut Unit {
        &mut *self.unit as *mut Unit
    }

    /// The crates of the program, by name.
    pub fn has_crate(&self, name: &str) -> bool {
        self.unit.prog.crates.iter().any(|c| self.unit.prog.syms.str(c.name) == name)
    }

    pub fn crate_count(&self) -> usize {
        self.unit.prog.crates.len()
    }

    /// Whether any file of folder `dir` was read into the program.
    pub fn read_any_file_of(&self, dir: &str) -> bool {
        let prefix = format!("{dir}/");
        self.unit.prog.file_paths.iter().any(|p| p.starts_with(&prefix))
    }

    pub fn is_loaded(&self, name: &str) -> bool {
        self.loaded.iter().any(|l| l.name == name)
    }

    /// The boot: matched drivers loaded in **safe-Rust sandbox mode by default**, compiled ahead
    /// of time at O3 in RAM, then probed.
    #[allow(dead_code)]
    pub fn boot(pal: &'static KernelPalTable, policy: TrustPolicy) -> Result<(DriverManager, BootReport), String> {
        Self::boot_with_sandbox(pal, policy, SandboxPolicy::EnforceSafe)
    }

    /// Boot with an explicit `sandbox` policy (used by privileged test suites that explicitly opt
    /// in non-USB legacy test drivers; USB drivers remain unconditionally sandboxed).
    pub fn boot_with_sandbox(pal: &'static KernelPalTable, policy: TrustPolicy, sandbox: SandboxPolicy) -> Result<(DriverManager, BootReport), String> {
        let (catalog, errors) = scan_catalog();
        for e in &errors {
            println!("[driver-mgr] catalog: {e}");
        }
        Self::boot_catalog(pal, policy, sandbox, catalog)
    }

    fn boot_catalog(pal: &'static KernelPalTable, policy: TrustPolicy, sandbox: SandboxPolicy, catalog: Vec<CatalogEntry>) -> Result<(DriverManager, BootReport), String> {
        driver_pal::init(pal)?;
        prepare_compiler();
        let mut report = BootReport::default();
        let inventory = probe_inventory(pal);
        println!(
            "[driver-mgr] inventory: {} PCI functions, roles {:?}",
            inventory.pci.len(),
            inventory.roles
        );
        let mut boot_drivers: Vec<(CatalogEntry, DriverExecutionMode)> = Vec::new();
        for entry in &catalog {
            let m = &entry.manifest;
            if !m.load_stage.at_boot() {
                continue;
            }
            if !m.matches_inventory(&inventory) {
                println!("[driver-mgr] skip {}: no matching hardware", m.name);
                report.skipped_absent.push(m.name.clone());
                continue;
            }
            match check_trust(entry, policy).and_then(|v| check_safety(entry, sandbox).map(|mode| (v, mode))) {
                Ok((v, mode)) => {
                    println!("[driver-mgr] match {} {} ({}; mode {:?}; caps {:?})", m.name, m.version, verdict_text(&v), mode, m.capabilities);
                    report.matched.push(m.name.clone());
                    boot_drivers.push((entry.clone(), mode));
                }
                Err(e) => {
                    println!("[driver-mgr] refuse {}: {e}", m.name);
                    report.refused.push(m.name.clone());
                }
            }
        }

        // One program: std, the driver API and the matched boot drivers.
        let t_load = Instant::now();
        let session = Arc::new(relax_compiler::Session::default());
        let cfg = relax_compiler::cfg::CfgSet::host(&session, &[]);
        let mut prog = Program::new(&session);
        let (core, base_deps) = relax_compiler::load_std_crates(&session, &mut prog)?;
        let krate_api = prog.load_crate_deferred(DRIVER_API, DRIVER_API_ROOT, 2021, cfg.clone(), base_deps.clone())?;
        let mut krates = Vec::new();
        for (entry, _mode) in &boot_drivers {
            let m = &entry.manifest;
            let mut deps = base_deps.clone();
            for dep in &m.deps {
                if dep != DRIVER_API {
                    return Err(format!("{}: dependency `{dep}` is not a crate drivers may use", m.name));
                }
                deps.push((prog.syms.intern(DRIVER_API), krate_api));
            }
            krates.push(prog.load_crate_deferred(&m.name, &m.root_src, 2021, cfg.clone(), deps)?);
        }
        prog.prelude_crate = Some(core);
        prog.resolve_imports();
        if !prog.errors.is_empty() {
            return Err(format!("the drivers do not load:\n{}", prog.errors.join("\n")));
        }
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        // Enforce Relax's compiler-level safe-Rust sandbox (expanded AST + resolved paths + const
        // checks) on every boot driver running in safe-sandbox mode before codegen.
        for ((entry, mode), &krate) in boot_drivers.iter().zip(&krates) {
            if *mode == DriverExecutionMode::SandboxedSafe {
                let violations = modules::verify_crate_sandbox(&prog, &tcx, krate);
                if !violations.is_empty() {
                    return Err(format!("{} refused by Relax safe-Rust sandbox:\n{}", entry.manifest.name, violations.join("\n")));
                }
            }
        }
        let mut unit = Unit::new(prog, tcx, core);
        let up = &mut *unit as *mut Unit;
        // a dynamic crate's load at run time finds the running unit through this
        unsafe { jit::set_runtime_unit(up) };
        report.load_ms = t_load.elapsed().as_millis();

        let mut mgr = DriverManager {
            unit,
            catalog,
            loaded: Vec::new(),
            policy,
            sandbox,
            fs_common_handle: None,
            fs_api_handle: None,
            fs_dispatch_entry: None,
        };
        let mut roots = Vec::new();
        for ((entry, _mode), &krate) in boot_drivers.iter().zip(&krates) {
            let m = &entry.manifest;
            let probe = mgr.slot_of(krate, &m.entry_probe).ok_or_else(|| format!("{} defines no `{}`", m.name, m.entry_probe))?;
            let remove = match &m.entry_remove {
                Some(name) => Some(mgr.slot_of(krate, name).ok_or_else(|| format!("{} defines no `{name}`", m.name))?),
                None => None,
            };
            roots.push(probe);
            roots.extend(remove);
            mgr.loaded.push(Loaded { name: m.name.clone(), krate, caps: m.capabilities.clone(), probe, remove, handle: None });
        }

        // Everything the drivers reach, ahead of their first call, at O3.
        let t_pre = Instant::now();
        let up = mgr.unit_ptr();
        report.precompile = unsafe { jit::precompile_o3_from(up, &roots, true) };
        report.precompile_ms = t_pre.elapsed().as_millis();

        for i in 0..mgr.loaded.len() {
            let value = mgr.run_entry(i, true, 0)?;
            report.probes.push((mgr.loaded[i].name.clone(), value));
        }
        Ok((mgr, report))
    }

    /// The slot of root function `name` of crate `krate`, made on the owner.
    fn slot_of(&mut self, krate: u32, name: &str) -> Option<u32> {
        let def = def_in(&self.unit.prog, krate, name)?;
        let unit = &mut self.unit;
        Some(owner::call(owner::Class::Program, || unit.fn_id(FnKey::Inst(def, vec![]))))
    }

    /// Runs loaded driver `i`'s probe (`probe`) or remove entry with its capabilities: the value
    /// it reported (`makepados_driver_api::report`); an entry that reports nothing failed.
    fn run_entry(&mut self, i: usize, probe: bool, arg: u64) -> Result<u64, String> {
        let (name, caps, slot) = {
            let l = &self.loaded[i];
            let slot = if probe { Some(l.probe) } else { l.remove };
            (l.name.clone(), l.caps.clone(), slot)
        };
        let Some(slot) = slot else { return Ok(0) };
        let compiled = self.unit.fns[slot as usize].is_compiled();
        if !compiled {
            return Err(format!("{name}'s {} entry has no code before its first call: the ahead-of-time compile missed it", if probe { "probe" } else { "remove" }));
        }
        let unit = &mut self.unit;
        let entry = owner::call(owner::Class::Program, || unit.entry(slot));
        let up = self.unit_ptr();
        let (reports0, _) = driver_pal::last_report();
        let ran = {
            let _scope = driver_pal::DriverScope::enter(&name, &caps);
            unsafe { jit::call_jit(up, entry, arg) }
        };
        let what = if probe { "probe" } else { "remove" };
        ran.map_err(|p| format!("{name}'s {what} panicked: {}", p.message))?;
        let (reports, value) = driver_pal::last_report();
        ensure(reports > reports0, || format!("{name}'s {what} returned without a report"))?;
        println!("[driver-mgr] {what} {name} = {value:#x}");
        Ok(value)
    }

    /// A device appeared: the hotplug driver for it loaded (`self.policy`).
    pub fn on_device_appeared(&mut self, device: HardwareMatch) -> Result<HotplugReport, LoadError> {
        self.on_device_appeared_with_policy(device, self.policy)
    }

    /// A hotplugged USB device appeared: binds its bounded [`UsbDeviceCap`] to the matched driver
    /// and compiles/probes it strictly in safe-Rust sandbox mode (`SandboxPolicy::EnforceSafe`).
    #[allow(dead_code)]
    pub fn on_usb_device_appeared(&mut self, device: HardwareMatch, cap: Box<dyn UsbDeviceCap + Send>) -> Result<HotplugReport, LoadError> {
        let driver_name = self
            .catalog
            .iter()
            .find(|e| e.manifest.load_stage.on_hotplug() && e.manifest.matches_device(&device) && !self.loaded.iter().any(|l| l.name == e.manifest.name))
            .map(|e| e.manifest.name.clone())
            .ok_or(LoadError::NoDriver)?;
        let handle = driver_pal::bind_usb_device(&driver_name, cap);
        let res = self.on_device_appeared_with_policy_and_sandbox(device, self.policy, SandboxPolicy::EnforceSafe);
        if res.is_err() {
            driver_pal::unbind_usb_device(handle);
        }
        res
    }

    /// `on_device_appeared` under policy `policy`.
    pub fn on_device_appeared_with_policy(&mut self, device: HardwareMatch, policy: TrustPolicy) -> Result<HotplugReport, LoadError> {
        let effective_sandbox = match device {
            HardwareMatch::UsbId { .. } | HardwareMatch::UsbClass { .. } | HardwareMatch::FsKind(_) => {
                SandboxPolicy::EnforceSafe
            }
            _ => self.sandbox,
        };
        self.on_device_appeared_with_policy_and_sandbox(device, policy, effective_sandbox)
    }

    /// `on_device_appeared` with explicit trust and sandbox policies. USB and filesystem drivers
    /// ALWAYS run under `SandboxPolicy::EnforceSafe` regardless of `sandbox`.
    pub fn on_device_appeared_with_policy_and_sandbox(
        &mut self,
        device: HardwareMatch,
        policy: TrustPolicy,
        sandbox: SandboxPolicy,
    ) -> Result<HotplugReport, LoadError> {
        let entry = self
            .catalog
            .iter()
            .find(|e| e.manifest.load_stage.on_hotplug() && e.manifest.matches_device(&device) && !self.loaded.iter().any(|l| l.name == e.manifest.name))
            .cloned()
            .ok_or(LoadError::NoDriver)?;
        let m = &entry.manifest;
        println!("[driver-mgr] device {device:?} appeared: driver {}", m.name);
        let effective_sandbox = if m.is_usb_driver()
            || m.is_fs_driver()
            || matches!(device, HardwareMatch::UsbId { .. } | HardwareMatch::UsbClass { .. } | HardwareMatch::FsKind(_))
        {
            SandboxPolicy::EnforceSafe
        } else {
            sandbox
        };
        let verdict = check_trust(&entry, policy)?;
        let mode = check_safety(&entry, effective_sandbox)?;
        self.load_hotplug(m, verdict, mode, None)
    }

    /// The caller verifies the exact source first. A read-only USB probe gets one summary
    /// per device, or zero for an empty inventory. Ordinary hotplug entries take no argument.
    fn load_hotplug(
        &mut self, m: &DriverManifest, verdict: TrustVerdict, mode: DriverExecutionMode, usb: Option<&[u64]>,
    ) -> Result<HotplugReport, LoadError> {
        let mut report = HotplugReport { name: m.name.clone(), verdict: verdict_text(&verdict), ..Default::default() };

        let up = self.unit_ptr();
        let t_load = Instant::now();
        let handle = match mode {
            DriverExecutionMode::SandboxedSafe => unsafe { modules::load_sandboxed_driver_crate(up, &m.name, &m.root_src, &m.deps) },
            DriverExecutionMode::PrivilegedUnsafeOptOut => unsafe { modules::load_trusted_crate(up, &m.name, &m.root_src, &m.deps) },
        }
        .map_err(|e| LoadError::Compile(format!("{} does not load: {e}", m.name)))?;
        report.krate = handle.krate;
        let prepared = (|| {
            report.load_ms = t_load.elapsed().as_millis();
            println!("[driver-mgr] {} loaded ({mode:?}) as crate {}", m.name, handle.krate);

            if usb.is_some() {
                let unit = &self.unit;
                let tys = &unit.tcx.tys;
                for (name, args) in [(&m.entry_probe, &[tys.u64_][..]), (m.entry_remove.as_ref().unwrap(), &[][..])] {
                    let valid = def_in(&unit.prog, handle.krate, name).is_some_and(|d| {
                        let def = unit.prog.def(d);
                        def.is_pub && def.scope == unit.prog.crates[handle.krate as usize].root_mod
                            && unit.tcx.fn_sig(&unit.prog, d).is_some_and(|sig| {
                                sig.n_generics == 0 && !sig.track_caller() && sig.params(tys) == args && sig.ret == tys.u64_
                            })
                    });
                    if !valid {
                        return Err(LoadError::Compile(format!("{}: invalid USB probe entry `{name}`", m.name)));
                    }
                }
            }
            let probe = self.slot_of(handle.krate, &m.entry_probe).ok_or_else(|| LoadError::Compile(format!("{} defines no `{}`", m.name, m.entry_probe)))?;
            let remove = match &m.entry_remove {
                Some(name) => Some(self.slot_of(handle.krate, name).ok_or_else(|| LoadError::Compile(format!("{} defines no `{name}`", m.name)))?),
                None => None,
            };
            let mut roots = vec![probe];
            roots.extend(remove);
            let t_pre = Instant::now();
            report.precompile = unsafe { jit::precompile_o3_from(up, &roots, true) };
            report.precompile_ms = t_pre.elapsed().as_millis();
            Ok((probe, remove))
        })();
        let (probe, remove) = match prepared {
            Ok(slots) => slots,
            Err(error) => {
                // SAFETY: this module has never been entered, or exposed to another thread.
                unsafe { modules::unload_trusted_crate(up, handle) };
                return Err(error);
            }
        };

        self.loaded.push(Loaded { name: m.name.clone(), krate: handle.krate, caps: m.capabilities.clone(), probe, remove, handle: Some(handle) });
        let i = self.loaded.len() - 1;
        let args = usb.filter(|words| !words.is_empty()).unwrap_or(&[0]);
        for &arg in args {
            report.probe = self.run_entry(i, true, arg).map_err(LoadError::Compile)?;
        }
        Ok(report)
    }

    /// Lazy-loads `/drivers/fs_common` (sandboxed safe Rust) and `/drivers/makepados_fs_api`
    /// (trusted host bridge) once on the first USB filesystem mount, O3-precompiling `fs_dispatch`.
    #[allow(dead_code)]
    pub fn ensure_fs_runtime(&mut self) -> Result<u64, LoadError> {
        if let Some(entry) = self.fs_dispatch_entry {
            return Ok(entry);
        }
        let common_files = driver_files(Path::new(FS_COMMON_DIR)).map_err(LoadError::Compile)?;
        for (rel, bytes) in &common_files {
            if rel.ends_with(".rs") {
                let text = std::str::from_utf8(bytes).map_err(|_| {
                    LoadError::UnsafeForbidden(FS_COMMON.to_string(), SourceSafetyError::InvalidUtf8 { file: rel.clone() })
                })?;
                scan_safe_rust_source(rel, text).map_err(|e| LoadError::UnsafeForbidden(FS_COMMON.to_string(), e))?;
            }
        }

        let up = self.unit_ptr();
        let h_common = unsafe { modules::load_sandboxed_driver_crate(up, FS_COMMON, FS_COMMON_ROOT, &[]) }
            .map_err(|e| LoadError::Compile(format!("{FS_COMMON} does not load: {e}")))?;
        let h_api = unsafe { modules::load_trusted_crate(up, FS_API, FS_API_ROOT, &[FS_COMMON.to_string()]) }
            .map_err(|e| LoadError::Compile(format!("{FS_API} does not load: {e}")))?;

        let dispatch_slot = self
            .slot_of(h_api.krate, "fs_dispatch")
            .ok_or_else(|| LoadError::Compile(format!("{FS_API} defines no `fs_dispatch`")))?;
        let _ = unsafe { jit::precompile_o3_from(up, &[dispatch_slot], true) };

        let unit = &mut self.unit;
        let entry = owner::call(owner::Class::Program, || unit.entry(dispatch_slot));
        self.fs_common_handle = Some(h_common);
        self.fs_api_handle = Some(h_api);
        self.fs_dispatch_entry = Some(entry);
        Ok(entry)
    }

    #[allow(dead_code)]
    pub fn fs_dispatch_entry(&self) -> Option<u64> {
        self.fs_dispatch_entry
    }

    /// Ensures the matching safe-Rust filesystem driver for `kind` is compiled and probed,
    /// returning its driver name immediately (0 ms) if already loaded.
    #[allow(dead_code)]
    pub fn ensure_fs_driver(&mut self, kind: FsKind) -> Result<String, LoadError> {
        let key = kind.manifest_key().ok_or(LoadError::NoDriver)?;
        self.ensure_fs_runtime()?;
        let matcher = HardwareMatch::FsKind(key.to_string());
        if let Some(existing) = self.catalog.iter().find(|e| {
            e.manifest.matches_device(&matcher) && self.loaded.iter().any(|l| l.name == e.manifest.name)
        }) {
            return Ok(existing.manifest.name.clone());
        }
        let report = self.on_device_appeared_with_policy_and_sandbox(matcher, self.policy, SandboxPolicy::EnforceSafe)?;
        Ok(report.name)
    }

    /// Unloads a loaded filesystem driver only once `fs_bridge` confirms zero active mounts use it.
    #[allow(dead_code)]
    pub fn unload_fs_driver(&mut self, name: &str) -> Result<u64, String> {
        let active = crate::fs_bridge::active_mounts_for_driver(name);
        if active != 0 {
            return Err(format!("{name} still backs {active} mounted volume(s)"));
        }
        self.unload_driver(name)
    }

    /// Runs driver `name`'s remove entry, retires its host capability handles, and takes its code
    /// out of the unit (a hotplug driver).
    pub fn unload_driver(&mut self, name: &str) -> Result<u64, String> {
        let i = self.loaded.iter().position(|l| l.name == name).ok_or_else(|| format!("{name} is not loaded"))?;
        if self.loaded[i].handle.is_none() {
            return Err(format!("{name} is a boot driver: it stays"));
        }
        let removed = self.run_entry(i, false, 0)?;
        driver_pal::release_driver_resources(name);
        let l = self.loaded.remove(i);
        let up = self.unit_ptr();
        unsafe { modules::unload_trusted_crate(up, l.handle.expect("checked above")) };
        println!("[driver-mgr] unloaded {name} (crate {})", l.krate);
        Ok(removed)
    }
}

/// The provisioned driver name selects a single hotplug crate, independent of the test catalog.
#[cfg(target_arch = "x86_64")]
pub const LIVE_MARKER: &str = "/sys/live_drivers";

#[cfg(target_arch = "x86_64")]
fn live_probe() -> Result<CatalogEntry, String> {
    let name = std::fs::read_to_string(LIVE_MARKER).map_err(|e| e.to_string())?;
    let (catalog, _) = scan_catalog();
    let entry = catalog.into_iter().find(|e| e.manifest.name == name.trim() && e.dir == format!("{DRIVERS_ROOT}/{}", e.manifest.name))
        .ok_or("missing live driver manifest")?;
    let m = &entry.manifest;
    if m.name == DRIVER_API || m.root_src != format!("{}/src/lib.rs", entry.dir)
        || m.load_stage != makepad_os_core::driver::LoadStage::Hotplug || m.entry_remove.is_none()
        || m.deps != [DRIVER_API] || !m.capabilities.is_empty() || m.allow_unsafe
        || !m.matches_device(&HardwareMatch::PlatformRole("usb".into()))
    {
        return Err("live USB probes must be removable, single-file, capability-free hotplug drivers".into());
    }
    Ok(entry)
}

#[cfg(target_arch = "x86_64")]
impl DriverManager {
    /// The driver receives only inventory data. No endpoint is opened, claimed or read.
    /// Bits 0..15 VID, 16..31 PID, 32..39 class, 40..47 speed and 48..55 interface count.
    fn probe_source(&mut self, entry: &CatalogEntry, source: &[u8]) -> Result<u32, String> {
        let files = [("src/lib.rs", source)];
        let mut m = entry.manifest.clone();
        let digest = compute_driver_tree_digest(&entry.raw, &files);
        let verdict = verify_driver_trust(self.policy, &m, &digest, &verify_signature).map_err(|e| e.to_string())?;
        let mode = verify_driver_safety(SandboxPolicy::EnforceSafe, &m, &files).map_err(|e| e.to_string())?;
        // Relax snapshots each source path for the unit's lifetime, including after an
        // unload. Give distinct source revisions distinct paths, stable across boots.
        let revision: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        m.root_src = format!("/tmp/live-{revision}.rs");
        std::fs::write(&m.root_src, source).map_err(|e| e.to_string())?;
        let inventory: Vec<_> = crate::usb_bridge::usb_devices().into_iter().map(|d| {
            u64::from(d.vendor) | u64::from(d.product) << 16 | u64::from(d.class) << 32
                | u64::from(d.speed) << 40 | u64::from(d.interfaces) << 48
        }).collect();
        println!("[driver-mgr] USB inventory: {} devices", inventory.len());
        let loaded = self.load_hotplug(&m, verdict, mode, Some(&inventory));
        shim::invalidate_ram_path(&m.root_src);
        loaded.map_err(|e| e.to_string())?;
        self.unit.prog.file_paths.iter().rposition(|p| p == &m.root_src).map(|i| i as u32)
            .ok_or_else(|| "missing live probe file".into())
    }

    fn replace_probe(
        &mut self, pal: &KernelPalTable, entry: &CatalogEntry, path: &str, source: &[u8],
    ) -> Result<u32, (makepad_os_core::ota::OtaStatus, String)> {
        use makepad_os_core::ota::OtaStatus::{BadPayload, InternalError};
        let m = &entry.manifest;
        if path != m.root_src {
            return Err((BadPayload, "not the selected driver source".into()));
        }
        let text = std::str::from_utf8(source).map_err(|e| (BadPayload, e.to_string()))?;
        scan_safe_rust_source(path, text).map_err(|e| (BadPayload, e.to_string()))?;
        let previous = std::fs::read(path).map_err(|e| (InternalError, e.to_string()))?;
        // Only this thread can call these synchronous entries. Removal must report success
        // before any code or capabilities are retired, even when replacing a failed probe.
        if self.is_loaded(&m.name) {
            self.unload_driver(&m.name).map_err(|e| (InternalError, e))?;
        }
        let install = self.probe_source(entry, source).map_err(|e| (BadPayload, e)).and_then(|file| {
            crate::patch_srv::store_source(pal, path, source).map_err(|e| (InternalError, e))?;
            Ok(file)
        });
        if let Err((_, why)) = &install {
            if self.is_loaded(&m.name) {
                self.unload_driver(&m.name).map_err(|e| (InternalError, format!("{why}; removal failed: {e}")))?;
            }
            self.probe_source(entry, &previous).map_err(|e| (InternalError, format!("{why}; restore failed: {e}")))?;
        }
        install
    }
}

/// A dedicated development image. The kernel authenticates patches. The immutable store
/// marker selects the only writable source. Neither the API nor any manifest is patchable.
#[cfg(target_arch = "x86_64")]
pub fn live_main(pal: &'static KernelPalTable) -> bool {
    let start = || -> Result<_, String> {
        let entry = live_probe()?;
        let (mgr, _) = DriverManager::boot_catalog(pal, TrustPolicy::DevAllowUnsigned, SandboxPolicy::EnforceSafe, Vec::new())?;
        Ok((mgr, entry))
    };
    let (mut mgr, entry) = match start() {
        Ok(pair) => pair,
        Err(e) => {
            println!("[driver-mgr] cannot start live probes: {e}");
            return false;
        }
    };
    let path = &entry.manifest.root_src;
    let initial = std::fs::read(path).map_err(|e| e.to_string()).and_then(|source| mgr.probe_source(&entry, &source));
    if let Err(e) = initial {
        println!("[driver-mgr] initial probe failed: {e}");
    }
    println!("[driver-mgr] live USB probe ready: {path}");
    let mut seq = (pal.ota_patch_wait)(0, 0);
    while !crate::ipc::STOP_DOMAINS.load(Ordering::Acquire) {
        let result = crate::patch_srv::wait_and_handle_patch(pal, seq, -1, |path, source| mgr.replace_probe(pal, &entry, path, source));
        seq = (pal.ota_patch_wait)(seq, 0);
        match result {
            Ok(stats) => println!("[driver-mgr] installed {} in {} us", stats.path, stats.patch_us),
            Err(e) => println!("[driver-mgr] patch refused: {e}"),
        }
    }
    !mgr.is_loaded(&entry.manifest.name) || mgr.unload_driver(&entry.manifest.name).is_ok()
}

// ---------------------------------------------------------------------------------------------
// The gate of kvm_test_aot_cache.sh: one boot of four on one store
// ---------------------------------------------------------------------------------------------

const HOST_BRIDGE: &str = "host_bridge_probe";
const ABSENT: &str = "absent_fpga";
const HOTPLUG: &str = "hotplug_sensor";
const UNSIGNED: &str = "unsigned_rejected";
/// host_bridge_probe's probe value, v1 and v2 of its source.
const PROBE_TAGS: [u64; 2] = [0x5052_4f42_0001, 0x5052_4f42_0002];
const HOTPLUG_TAG: u64 = 0x484f_5450_0001;
const HOTPLUG_REMOVED: u64 = 0x484f_5450_00ff;
/// The simulated hotplug: the sensor's PCI function, and the one of the unsigned driver.
const HOTPLUG_DEVICE: HardwareMatch = HardwareMatch::PciId { vendor: 0x1af4, device: 0x9999 };
const UNSIGNED_DEVICE: HardwareMatch = HardwareMatch::PciId { vendor: 0x1af4, device: 0x7777 };

/// One boot of the gate: the boot drivers, a hotplug and its unload, and the signing policy. Each
/// step prints a machine-read `[aot]` line; the script compares them across the four boots.
pub fn gate_main(pal: &'static KernelPalTable) -> bool {
    use crate::step;
    use std::panic::AssertUnwindSafe;
    let mut running: Option<DriverManager> = None;
    let mut boot_line = String::new();
    let boot_ok = step("aot_driver_boot_matched_o3_ok", AssertUnwindSafe(|| {
        let t = Instant::now();
        // Legacy KVM AOT-cache fixture exercises privileged opt-out drivers; real boots use
        // `DriverManager::boot` (`SandboxPolicy::EnforceSafe`).
        let (mgr, r) = DriverManager::boot_with_sandbox(
            pal,
            TrustPolicy::DevAllowUnsigned,
            SandboxPolicy::AllowPrivilegedTestOptOut { require_source_marker: false },
        )?;
        let boot_ms = t.elapsed().as_millis();
        ensure(r.matched == [HOST_BRIDGE], || format!("matched {:?}, not [{HOST_BRIDGE}]", r.matched))?;
        ensure(r.refused.is_empty(), || format!("the trust gate refused boot drivers {:?}", r.refused))?;
        ensure(r.skipped_absent.iter().any(|n| n == ABSENT), || format!("{ABSENT} was not skipped: skipped {:?}", r.skipped_absent))?;
        ensure(!mgr.has_crate(ABSENT) && !mgr.read_any_file_of(&format!("{DRIVERS_ROOT}/{ABSENT}")), || format!("{ABSENT} (no hardware for it) reached the compiler"))?;
        let probe = r.probes.iter().find(|(n, _)| n == HOST_BRIDGE).map(|p| p.1);
        ensure(probe.is_some_and(|v| PROBE_TAGS.contains(&v)), || format!("{HOST_BRIDGE}'s probe gave {probe:x?}, not one of {PROBE_TAGS:x?}"))?;
        let p = &r.precompile;
        ensure(p.visited > 0 && p.visited == p.already_compiled + p.linked_from_cache + p.compiled_o3 + p.compiled_fallback, || format!("the walk's counts do not add up: {p:?}"))?;
        ensure(mgr.unit.cache.is_none(), || "unexpected driver cache".to_string())?;
        ensure(driver_pal::REFUSED_CALLS.load(Ordering::Relaxed) == 0, || "a driver made a call its manifest does not allow".to_string())?;
        boot_line = format!(
            "[aot] boot visited={} already={} linked={} compiled_o3={} fallback={} load_ms={} precompile_ms={} boot_ms={} probe={:#x}",
            p.visited, p.already_compiled, p.linked_from_cache, p.compiled_o3, p.compiled_fallback,
            r.load_ms, r.precompile_ms, boot_ms, probe.unwrap_or(0)
        );
        println!("{boot_line}");
        running = Some(mgr);
        Ok(format!("{HOST_BRIDGE} matched and run, {ABSENT} skipped; {} slots: {} linked, {} built at O3, {} fallback", p.visited, p.linked_from_cache, p.compiled_o3, p.compiled_fallback))
    }));
    let Some(mut mgr) = running else { return false };
    let mut passed = boot_ok;

    passed &= step("aot_driver_hotplug_load_o3_ok", AssertUnwindSafe(|| {
        let r = mgr.on_device_appeared(HOTPLUG_DEVICE).map_err(|e| e.to_string())?;
        ensure(r.name == HOTPLUG, || format!("the device got {}, not {HOTPLUG}", r.name))?;
        ensure(r.probe == HOTPLUG_TAG, || format!("{HOTPLUG}'s probe gave {:#x}, not {HOTPLUG_TAG:#x}", r.probe))?;
        let p = &r.precompile;
        println!(
            "[aot] hotplug name={} krate={} visited={} already={} linked={} compiled_o3={} fallback={} load_ms={} precompile_ms={} probe={:#x}",
            r.name, r.krate, p.visited, p.already_compiled, p.linked_from_cache, p.compiled_o3, p.compiled_fallback, r.load_ms, r.precompile_ms, r.probe
        );
        Ok(format!("{} ({}) loaded into the running unit as crate {}: {} linked, {} built at O3, {} fallback", r.name, r.verdict, r.krate, p.linked_from_cache, p.compiled_o3, p.compiled_fallback))
    }));

    passed &= step("aot_driver_hotplug_unload_ok", AssertUnwindSafe(|| {
        let removed = mgr.unload_driver(HOTPLUG)?;
        ensure(removed == HOTPLUG_REMOVED, || format!("{HOTPLUG}'s remove gave {removed:#x}, not {HOTPLUG_REMOVED:#x}"))?;
        ensure(!mgr.is_loaded(HOTPLUG), || format!("{HOTPLUG} is still loaded"))?;
        ensure(mgr.unload_driver(HOST_BRIDGE).is_err(), || "a boot driver was unloaded".to_string())?;
        println!("[aot] unload name={HOTPLUG} remove={removed:#x}");
        Ok(format!("{HOTPLUG}'s remove ran ({removed:#x}) and its code was retired"))
    }));

    passed &= step("aot_driver_require_signed_refuses_unsigned_ok", AssertUnwindSafe(|| {
        let crates = mgr.crate_count();
        match mgr.on_device_appeared_with_policy(UNSIGNED_DEVICE, TrustPolicy::RequireSigned) {
            Err(LoadError::Untrusted(name, TrustError::UnsignedDriverRefused)) if name == UNSIGNED => {}
            Err(e) => return Err(format!("{UNSIGNED} was refused for another reason: {e}")),
            Ok(r) => return Err(format!("{UNSIGNED} loaded under RequireSigned (probe {:#x})", r.probe)),
        }
        ensure(mgr.crate_count() == crates && !mgr.has_crate(UNSIGNED), || format!("{UNSIGNED} reached the program"))?;
        ensure(!mgr.read_any_file_of(&format!("{DRIVERS_ROOT}/{UNSIGNED}")), || format!("a file of {UNSIGNED} was parsed"))?;
        println!("[aot] require_signed name={UNSIGNED} refused=1 parsed=0");
        Ok(format!("{UNSIGNED} refused before a token was parsed"))
    }));

    if passed {
        println!("MAKEPADOS_AOT_DRIVERS_PASS: {}", boot_line.trim_start_matches("[aot] boot "));
    }
    let _ = std::io::Write::flush(&mut std::io::stdout());
    // The image ends with this boot: nothing is torn down.
    std::mem::forget(mgr);
    passed
}
