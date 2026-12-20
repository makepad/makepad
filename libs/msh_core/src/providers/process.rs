use super::super::{FsErr, ProcessV1};
#[cfg(unix)]
use super::super::io_err;
#[cfg(unix)]
use std::path::Path;

#[cfg(target_os = "linux")]
pub(super) fn list() -> Result<Vec<ProcessV1>, FsErr> {
    let root = Path::new("/proc");
    let mut processes = Vec::new();
    for dir in std::fs::read_dir(root).map_err(|e| io_err(root, e))? {
        let dir = dir.map_err(|e| io_err(root, e))?;
        let Some(pid) = dir.file_name().to_str().and_then(|s| s.parse().ok()) else { continue };
        // A process can exit or become inaccessible between readdir and open.
        if let Ok(name) = std::fs::read_to_string(dir.path().join("comm")) {
            processes.push(ProcessV1 { pid, name: name.trim_end().into() });
        }
    }
    processes.sort_unstable_by_key(|p| p.pid);
    Ok(processes)
}

#[cfg(unix)]
fn run(command: &str, args: &[&str]) -> Result<Vec<u8>, FsErr> {
    let path = Path::new(command);
    let result = std::process::Command::new(path).env_clear().args(args).output().map_err(|e| io_err(path, e))?;
    if result.status.success() {
        Ok(result.stdout)
    } else {
        Err(FsErr::Io { path: path.into(), message: String::from_utf8_lossy(&result.stderr).trim().into() })
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(super) fn list() -> Result<Vec<ProcessV1>, FsErr> {
    let output = run("/bin/ps", &["-axo", "pid=,comm="])?;
    Ok(String::from_utf8_lossy(&output).lines().filter_map(|line| {
        let (pid, name) = line.trim().split_once(char::is_whitespace)?;
        Some(ProcessV1 { pid: pid.parse().ok()?, name: name.trim_start().into() })
    }).collect())
}

#[cfg(unix)]
pub(super) fn signal(pid: u32, sig: i32) -> Result<(), FsErr> {
    if pid <= 1 || pid == std::process::id() || pid > i32::MAX as u32 || sig < 0 {
        return Err(FsErr::ProtectedPath(pid.to_string().into()));
    }
    run("/bin/kill", &[&format!("-{sig}"), &pid.to_string()]).map(|_| ())
}

#[cfg(not(unix))]
pub(super) fn list() -> Result<Vec<ProcessV1>, FsErr> {
    Err(FsErr::Io { path: "ps".into(), message: "process listing unavailable on this platform".into() })
}

#[cfg(not(unix))]
pub(super) fn signal(pid: u32, _sig: i32) -> Result<(), FsErr> {
    Err(FsErr::Io { path: pid.to_string().into(), message: "signals unavailable on this platform".into() })
}
