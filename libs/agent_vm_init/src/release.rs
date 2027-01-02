//! How a build guest gives its `/target` disk back whole.
//!
//! The host asks the worker, but only PID 1 may end processes it did not start, and those have to
//! end first: one with a file open for writing keeps the file system from turning read-only. So the
//! worker asks PID 1 over a socket it was started with, and hands the answer to the host. PID 1
//! spares the worker, which holds the host's transport.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// How long killed processes get to let go of the disk. The host waits for longer.
const PATIENCE: Duration = Duration::from_secs(5);
const EBUSY: i32 = 16;
const ESRCH: i32 = 3;

/// The worker's end of the socket to PID 1.
static INIT: OnceLock<UnixStream> = OnceLock::new();

/// Names the socket [`request`] asks over.
pub fn connect(init: UnixStream) -> io::Result<()> {
    init.peer_addr()?;
    INIT.set(init).map_err(|_| io::Error::other("PID 1 is connected already"))
}

/// The worker: has PID 1 give the disk back and waits for its answer.
pub fn request() -> io::Result<()> {
    let mut init = INIT.get().ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no PID 1 to ask for the target disk"))?;
    init.write_all(&[1])?;
    let mut len = [0; 2];
    init.read_exact(&mut len)?;
    let mut reason = vec![0; usize::from(u16::from_le_bytes(len))];
    init.read_exact(&mut reason)?;
    if reason.is_empty() { Ok(()) } else { Err(io::Error::other(String::from_utf8_lossy(&reason).into_owned())) }
}

/// PID 1: answers each [`request`] with how `release` went, until the worker is gone.
pub fn serve(mut worker: UnixStream, mut release: impl FnMut() -> io::Result<()>) {
    while worker.read_exact(&mut [0]).is_ok() {
        // An empty reason says it is done.
        let mut reason = release().err().map_or_else(String::new, |e| format!("PID 1: {e}")).into_bytes();
        reason.truncate(usize::from(u16::MAX));
        let answer = [&(reason.len() as u16).to_le_bytes()[..], &reason].concat();
        if worker.write_all(&answer).is_err() { return; }
    }
}

/// Ends all `strays` with `kill`, then turns the disk read-only with `remount`.
pub fn release(mut strays: impl FnMut() -> io::Result<Vec<i32>>, mut kill: impl FnMut(i32) -> io::Result<()>,
    mut remount: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let started = Instant::now();
    loop {
        let left = strays()?;
        for &pid in &left { kill(pid)?; }
        let busy = if !left.is_empty() {
            io::Error::other(format!("processes {left:?} do not end"))
        } else {
            match remount() {
                Err(e) if e.raw_os_error() == Some(EBUSY) => e,
                result => return result,
            }
        };
        if started.elapsed() >= PATIENCE { return Err(busy); }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The processes in `proc` that still run, without PID 1, `worker` and the kernel's own threads.
pub fn strays(proc: &Path, worker: i32) -> io::Result<Vec<i32>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(proc)? {
        let entry = entry?;
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<i32>().ok()) else { continue };
        if pid == 1 || pid == worker { continue; }
        let stat = match std::fs::read(entry.path().join("stat")) {
            Ok(stat) => stat,
            // It has just ended: before its status was opened, or before it was read.
            Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(ESRCH) => continue,
            Err(e) => return Err(io::Error::new(e.kind(), format!("status of process {pid}: {e}"))),
        };
        if runs(&stat) { found.push(pid); }
    }
    Ok(found)
}

/// Whether `/proc/<pid>/stat` is of a program that has not ended. One that cannot be read counts.
fn runs(stat: &[u8]) -> bool {
    const PF_KTHREAD: u32 = 0x0020_0000;
    // The program's name stands in parentheses and may hold any byte, those too.
    let after = stat.iter().rposition(|&b| b == b')').map_or(0, |at| at + 1);
    let mut fields = std::str::from_utf8(&stat[after..]).unwrap_or("").split_ascii_whitespace();
    let ended = matches!(fields.next(), Some("Z" | "X"));
    let kernel = fields.nth(5).and_then(|flags| flags.parse::<u32>().ok()).is_some_and(|flags| flags & PF_KTHREAD != 0);
    !ended && !kernel
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strays_are_all_programs_but_pid_1_and_the_worker() {
        let proc = std::env::temp_dir().join(format!("agent-vm-strays-{}", std::process::id()));
        let stats = [("1", "1 (init) S 0 1 1 0 -1 4194560 0"), ("7", "7 (agent-init) S 1 1 1 0 -1 4194304 0"),
            ("2", "2 (kthreadd) S 0 0 0 0 -1 2129984 0"), ("20", "20 (cargo) S 7 20 20 0 -1 4194304 0"),
            ("21", "21 (a) Z 1 (b) R 7 21 21 0 -1 4194304 0"), ("22", "22 (sh) Z 7 22 22 0 -1 4227084 0"), ("23", "")];
        for (pid, stat) in stats {
            std::fs::create_dir_all(proc.join(pid)).unwrap();
            std::fs::write(proc.join(pid).join("stat"), stat).unwrap();
        }
        for other in ["24", "sys"] { std::fs::create_dir(proc.join(other)).unwrap(); }
        let mut found = strays(&proc, 7).unwrap();
        found.sort_unstable();
        assert_eq!(found, [20, 21, 23]);
        // One whose status cannot be read may hold the disk.
        std::fs::create_dir_all(proc.join("25/stat")).unwrap();
        assert!(strays(&proc, 7).unwrap_err().to_string().starts_with("status of process 25: "));
        std::fs::remove_dir_all(&proc).unwrap();
        assert!(strays(&proc, 7).is_err());
    }

    #[test]
    fn the_disk_turns_read_only_once_nothing_runs_and_nothing_holds_it() {
        let (mut rounds, mut killed, mut busy) = (vec![vec![], vec![9], vec![8, 9]], Vec::new(), 2);
        release(|| Ok(rounds.pop().unwrap_or_default()), |pid| { killed.push(pid); Ok(()) }, || {
            busy -= 1;
            if busy > 0 { Err(io::Error::from_raw_os_error(EBUSY)) } else { Ok(()) }
        }).unwrap();
        assert_eq!((killed, busy), (vec![8, 9, 9], 0));
        let failed = release(|| Ok(Vec::new()), |_| Ok(()), || Err(io::Error::other("lost a write")));
        assert_eq!(failed.unwrap_err().to_string(), "lost a write");
        let refused = release(|| Ok(vec![5]), |_| Err(io::Error::other("not PID 1")), || panic!("processes are left"));
        assert_eq!(refused.unwrap_err().to_string(), "not PID 1");
    }
}
