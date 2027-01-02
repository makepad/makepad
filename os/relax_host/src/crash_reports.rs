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

/// How many guest reports nobody acked are kept: a machine off the fleet with a guest that crashes
/// in a loop keeps the newest.
const VM_REPORTS_KEPT: usize = 50;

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
        ids.extend(self.vm_ids());
        ids
    }

    /// The guests' reports, oldest first (a run is named by its time).
    fn vm_ids(&self) -> Vec<String> {
        let mut vms: Vec<String> = fs::read_dir(&self.cache).into_iter().flatten().flatten().filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".txt")?;
            (id.starts_with("vm-") && valid_id(id)).then(|| id.to_string())
        }).collect();
        vms.sort();
        vms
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
    /// returns, and whole once listed: a scan racing it never uploads half a report. The acked
    /// guest reports go then, and the oldest of the others past [`VM_REPORTS_KEPT`].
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
        self.prune_vms();
        Ok(id)
    }

    fn prune_vms(&self) {
        let (acked, pending): (Vec<String>, Vec<String>) = self.vm_ids().into_iter().partition(|id| self.acked(id));
        let over = &pending[..pending.len().saturating_sub(VM_REPORTS_KEPT)];
        if !over.is_empty() {
            println!("[crash] {} guest reports nobody acked go: the newest {VM_REPORTS_KEPT} stay", over.len());
        }
        for id in acked.iter().chain(over) {
            // (the marker last: a report without one would be uploaded again)
            if fs::remove_file(self.cache.join(format!("{id}.txt"))).is_ok() {
                let _ = fs::remove_file(self.cache.join("acked").join(id));
            }
        }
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

/// The launches from stored code that did not come up. A generation is named here before its code is
/// entered and struck out once the app has run for a while, so what is left at the next boot passed
/// every check of its seal and still ended the machine or the app.
pub struct LaunchStrikes(PathBuf);

impl LaunchStrikes {
    /// One end can be a power cut.
    const STRIKES: u32 = 2;
    /// The generations remembered, the newest last.
    const KEPT: usize = 8;

    pub fn new(path: impl Into<PathBuf>) -> Self { Self(path.into()) }

    fn read(&self) -> Vec<(String, u32)> {
        fs::read_to_string(&self.0).unwrap_or_default().lines()
            .filter_map(|line| line.split_once(' ')).filter_map(|(name, n)| Some((name.to_string(), n.parse().ok()?))).collect()
    }

    /// Whole and durable, or as it was.
    fn write(&self, marks: &[(String, u32)]) -> io::Result<()> {
        if let Some(dir) = self.0.parent() { fs::create_dir_all(dir)?; }
        let written = self.0.with_extension("new");
        let mut file = File::create(&written)?;
        for (name, n) in marks { writeln!(file, "{name} {n}")?; }
        file.sync_all()?;
        drop(file);
        fs::rename(&written, &self.0)
    }

    /// Why generation `name` is not entered again.
    pub fn refusal(&self, name: &str) -> Option<String> {
        let (_, n) = self.read().into_iter().find(|(known, _)| known == name)?;
        (n >= Self::STRIKES).then(|| format!("{name}: its last {n} launches did not come up"))
    }

    /// Before the code of generation `name` is entered.
    pub fn enter(&self, name: &str) -> io::Result<()> {
        let mut marks = self.read();
        let n = marks.iter().find(|(known, _)| known == name).map_or(0, |mark| mark.1);
        marks.retain(|(known, _)| known != name);
        marks.push((name.to_string(), n + 1));
        marks.drain(..marks.len().saturating_sub(Self::KEPT));
        self.write(&marks)
    }

    /// The app of generation `name` runs well.
    pub fn came_up(&self, name: &str) -> io::Result<()> {
        let mut marks = self.read();
        marks.retain(|(known, _)| known != name);
        self.write(&marks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new guest report takes the acked ones and their markers with it, and keeps the newest of
    /// those nobody acked.
    #[test]
    fn guest_reports_are_bounded() {
        let root = std::env::temp_dir().join(format!("crash-reports-bound-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dir = CrashDir::new(root.join("var"), root.join("cache"));
        let first = dir.save_vm("1000", "one\n").unwrap();
        dir.ack(&first).unwrap();
        assert!(dir.report(&first).is_some(), "an acked report can still be read");
        for run in 1001..=1000 + VM_REPORTS_KEPT + 3 {
            dir.save_vm(&run.to_string(), "again\n").unwrap();
        }
        assert_eq!(dir.report(&first), None);
        assert!(!dir.acked(&first), "its marker went with it");
        let pending = dir.pending();
        assert_eq!((pending.len(), pending[0].as_str()), (VM_REPORTS_KEPT, "vm-1004"));
        assert_eq!(pending.last().unwrap(), "vm-1053");
        fs::remove_dir_all(&root).unwrap();
    }

    /// A generation whose launches keep ending is refused, and the next one's failures are its own.
    #[test]
    fn a_generation_that_crashes_twice_is_not_entered_again() {
        let root = std::env::temp_dir().join(format!("launch-marks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // (each boot reads the file anew)
        let boot = || LaunchStrikes::new(root.join("makepad-wm"));
        assert_eq!(boot().refusal("archive-7"), None);
        boot().enter("archive-7").unwrap();
        assert_eq!(boot().refusal("archive-7"), None, "one end can be a power cut");
        boot().enter("archive-7").unwrap();
        assert!(boot().refusal("archive-7").is_some());
        // The fallback runs, and that does not clear the one it stands in for.
        boot().enter("pool-3").unwrap();
        boot().came_up("pool-3").unwrap();
        assert_eq!(boot().refusal("pool-3"), None);
        assert!(boot().refusal("archive-7").is_some());
        // One that came up starts over.
        boot().enter("pool-3").unwrap();
        assert_eq!(boot().refusal("pool-3"), None);
        for n in 0..LaunchStrikes::KEPT { boot().enter(&format!("pool-{}", 10 + n)).unwrap(); }
        assert_eq!(boot().read().len(), LaunchStrikes::KEPT);
        fs::remove_dir_all(&root).unwrap();
    }
}
