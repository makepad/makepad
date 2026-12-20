#![forbid(unsafe_code)]
//! The crash reports System Settings shows. MakepadOS's kernel harvests each
//! crash at boot into `/var/crash/`: `index` names the reports, one per line,
//! oldest first, and each `<name>.txt` starts with its summary line. Clearing
//! them marks their names under `/cache/crash/seen/`; the reports stay for
//! the fleet, which collects and acknowledges them on its own.

use std::fs;
use std::path::PathBuf;

pub struct CrashReports {
    kernel: PathBuf,
    seen: PathBuf,
}

/// A report name: lowercase letters, digits and `-` only, so no line of the
/// index names a path of its own.
fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl CrashReports {
    pub fn new(kernel: impl Into<PathBuf>, seen: impl Into<PathBuf>) -> Self {
        CrashReports { kernel: kernel.into(), seen: seen.into() }
    }

    /// This machine's.
    pub fn system() -> Self {
        Self::new("/var/crash", "/cache/crash/seen")
    }

    fn names(&self) -> Vec<String> {
        let index = fs::read_to_string(self.kernel.join("index")).unwrap_or_default();
        index.lines().map(str::trim).filter(|n| valid_name(n)).map(String::from).collect()
    }

    fn unseen(&self) -> impl Iterator<Item = String> + '_ {
        self.names().into_iter().filter(|name| !self.seen.join(name).exists())
    }

    /// The full text of each report not cleared yet, oldest first.
    pub fn pending(&self) -> Vec<String> {
        self.unseen()
            .filter_map(|name| fs::read(self.kernel.join(format!("{name}.txt"))).ok())
            .map(|text| String::from_utf8_lossy(&text).trim_end().to_string())
            .collect()
    }

    /// Clears every report shown now.
    pub fn clear(&self) -> Result<(), String> {
        let unseen: Vec<String> = self.unseen().collect();
        if unseen.is_empty() {
            return Ok(());
        }
        fs::create_dir_all(&self.seen).map_err(|e| format!("The crash reports could not be cleared: {e}"))?;
        for name in unseen {
            fs::write(self.seen.join(name), b"").map_err(|e| format!("The crash reports could not be cleared: {e}"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_show_oldest_first_until_cleared_and_stay_on_disk() {
        let root = std::env::temp_dir().join(format!("wm-crashes-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let kernel = root.join("var-crash");
        fs::create_dir_all(&kernel).unwrap();
        let reports = CrashReports::new(&kernel, root.join("seen"));
        assert!(reports.pending().is_empty(), "no index: no reports");
        fs::write(kernel.join("index"), "boot-7\n../etc/passwd\nboot-8\nboot-9\n").unwrap();
        fs::write(kernel.join("boot-7.txt"), "Kernel Fault at 0x40\npc 0x1000\n").unwrap();
        fs::write(kernel.join("boot-8.txt"), "App Domain Crash: files\n").unwrap();
        // boot-9 is named but its text is gone
        assert_eq!(reports.pending(), ["Kernel Fault at 0x40\npc 0x1000", "App Domain Crash: files"]);
        reports.clear().unwrap();
        assert!(reports.pending().is_empty());
        assert!(kernel.join("boot-7.txt").is_file(), "the fleet still collects the report");
        fs::write(kernel.join("index"), "boot-7\nboot-8\nboot-10\n").unwrap();
        fs::write(kernel.join("boot-10.txt"), "Kernel Panic\n").unwrap();
        assert_eq!(reports.pending(), ["Kernel Panic"], "a new crash shows after a clear");
        let _ = fs::remove_dir_all(&root);
    }
}
