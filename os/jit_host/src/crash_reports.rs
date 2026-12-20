//! The crash reports this machine keeps until the fleet acks them. The kernel harvests its own
//! at boot into `/var/crash/`: `index` names them, one per line, oldest first, and each
//! `<name>.txt` starts with its summary line. The store serves that directory read-only here, so
//! a guest VM's reports (`vm-<run>.txt`) and the acks of either (`acked/<id>`) are kept under
//! `/cache/crash/`, which persists.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::PathBuf;

/// The app a kernel report's record names.
pub const KERNEL_APP: &str = "makepados";
/// The app a guest VM report's record names.
pub const VM_APP: &str = "makepados-vm";

/// One report: its id (the kernel's crashed boot, or `vm-<run>`), its record's app, its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub id: String,
    pub app: &'static str,
    pub text: String,
}

/// A report id: lowercase letters, digits and `-` only, so no id read from a request names a
/// path of its own.
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub struct CrashDir {
    kernel: PathBuf,
    cache: PathBuf,
}

impl CrashDir {
    /// `kernel`: the kernel's harvest; `cache`: where guest reports and acks persist.
    pub fn new(kernel: impl Into<PathBuf>, cache: impl Into<PathBuf>) -> Self {
        Self { kernel: kernel.into(), cache: cache.into() }
    }

    /// This machine's: `/var/crash` and `/cache/crash`.
    pub fn system() -> Self {
        Self::new("/var/crash", "/cache/crash")
    }

    /// Every report, oldest first: the kernel's in its index's order, then the guests' by name.
    fn ids(&self) -> Vec<String> {
        let index = fs::read_to_string(self.kernel.join("index")).unwrap_or_default();
        let mut ids: Vec<String> = index.lines().map(str::trim).filter(|n| valid_id(n) && !n.starts_with("vm-")).map(String::from).collect();
        let mut vms: Vec<String> = fs::read_dir(&self.cache).into_iter().flatten().flatten().filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".txt")?;
            (id.starts_with("vm-") && valid_id(id)).then(|| id.to_string())
        }).collect();
        vms.sort();
        ids.extend(vms);
        ids
    }

    fn acked(&self, id: &str) -> bool {
        self.cache.join("acked").join(id).try_exists().unwrap_or(false)
    }

    /// The reports not acked yet, oldest first.
    pub fn pending(&self) -> Vec<String> {
        self.ids().into_iter().filter(|id| !self.acked(id)).collect()
    }

    /// A report, acked or not.
    pub fn report(&self, id: &str) -> Option<Report> {
        if !self.ids().iter().any(|i| i == id) {
            return None;
        }
        let (path, app) = if id.starts_with("vm-") {
            (self.cache.join(format!("{id}.txt")), VM_APP)
        } else {
            (self.kernel.join(format!("{id}.txt")), KERNEL_APP)
        };
        let text = String::from_utf8_lossy(&fs::read(path).ok()?).into_owned();
        Some(Report { id: id.to_string(), app, text })
    }

    /// Acks a report for good: its marker is durable before this returns. The markers of
    /// reports the kernel's index has since dropped go.
    pub fn ack(&self, id: &str) -> Result<(), String> {
        let ids = self.ids();
        if !ids.iter().any(|i| i == id) {
            return Err(format!("no crash report {id}"));
        }
        let acked = self.cache.join("acked");
        let marker = acked.join(id);
        fs::create_dir_all(&acked).and_then(|()| File::create(&marker)?.sync_all()).map_err(|e| format!("{}: {e}", marker.display()))?;
        for gone in fs::read_dir(&acked).into_iter().flatten().flatten().filter(|e| e.file_name().to_str().is_none_or(|n| !ids.iter().any(|i| i == n))) {
            let _ = fs::remove_file(gone.path());
        }
        Ok(())
    }

    /// Keeps a guest's report as `vm-<run>`, never over another. It is durable before this
    /// returns, and whole once listed: a scan racing it never uploads half a report.
    pub fn save_vm(&self, run: &str, text: &str) -> io::Result<String> {
        let id = format!("vm-{run}");
        if !valid_id(&id) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("crash report id {id}")));
        }
        let path = self.cache.join(format!("{id}.txt"));
        if path.try_exists()? {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("crash report {id}")));
        }
        fs::create_dir_all(&self.cache)?;
        let written = path.with_extension("txt.new");
        let mut file = File::create(&written)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&written, &path)?;
        Ok(id)
    }
}

/// A guest's report: its summary line first (`MakepadOS VM crash: ...`, as the kernel's start
/// `MakepadOS crash: ...`), then which guest and why, the VMM's report, and its console's last
/// bytes.
pub fn vm_report(guest: &str, runs: &[u32], why: &str, vmm: Option<&str>, console: &[u8]) -> String {
    let cause = vmm.and_then(|r| r.lines().next()).unwrap_or(why);
    let runs = match runs {
        [] => "no run".to_string(),
        runs => format!("run {}", runs.iter().map(u32::to_string).collect::<Vec<_>>().join(", ")),
    };
    let mut text = format!("MakepadOS VM crash: {cause} ({guest}, {runs})\n{why}\n");
    match vmm {
        Some(report) => text.push_str(&format!("VMM: {report}\n")),
        None => text.push_str("VMM: no exit of the guest's own (it ran until the host stopped it)\n"),
    }
    text.push_str(&format!("console: its last {} bytes\n", console.len()));
    text.push_str(&String::from_utf8_lossy(console));
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}
