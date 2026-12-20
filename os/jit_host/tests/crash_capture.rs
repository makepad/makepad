//! The crash reports a MakepadOS node keeps until the fleet acks them, and a guest's console
//! tail, on a scratch directory without the resident JIT or a VM.
#[path = "../src/crash_reports.rs"]
mod crash_reports;
#[path = "../src/console_tail.rs"]
mod console_tail;

use console_tail::{keep, ConsoleTail, CONSOLE_TAIL_BYTES};
use crash_reports::{vm_report, CrashDir, Report, KERNEL_APP, VM_APP};
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;

/// A scratch root: `var` the kernel's harvest, `cache` what persists for the host.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("crash-capture-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("var")).unwrap();
        Self(root)
    }

    fn dir(&self) -> CrashDir {
        CrashDir::new(self.0.join("var"), self.0.join("cache"))
    }

    /// The kernel harvested these boots' crashes, oldest first.
    fn harvest(&self, names: &[&str]) {
        let mut index = String::new();
        for name in names {
            fs::write(self.0.join("var").join(format!("{name}.txt")), format!("MakepadOS crash: panic on boot {name}\nrip 0xffffffff81000000\n")).unwrap();
            index.push_str(&format!("{name}\n"));
        }
        fs::write(self.0.join("var/index"), index).unwrap();
    }

    /// What the kernel's directory holds, sorted: the host never writes there.
    fn kernel_files(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.0.join("var")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The kernel's reports in its index's order and the guests' after them are pending until each
/// is acked; an ack is a durable marker in the cache (the kernel's directory is read-only to the
/// host), and a marker whose report the kernel's index dropped goes. Ids from a request never
/// name a path: an unknown or malformed one is no report.
#[test]
fn unacked_reports_stay_pending_until_acked() {
    let scratch = Scratch::new("ack");
    let dir = scratch.dir();
    assert!(dir.pending().is_empty(), "no harvest, no guest reports");
    scratch.harvest(&["00000000000000a1", "00000000000000b2"]);
    fs::write(scratch.0.join("var/index"), "00000000000000a1\n00000000000000b2\n../index\n\nVM-1\n").unwrap();
    let vm = dir.save_vm("1700000000000-0", "MakepadOS VM crash: guest reset (lease l1, run 7)\n").unwrap();
    assert_eq!(vm, "vm-1700000000000-0");
    let before = scratch.kernel_files();
    assert_eq!(dir.pending(), ["00000000000000a1", "00000000000000b2", "vm-1700000000000-0"]);
    let a1 = dir.report("00000000000000a1").unwrap();
    assert_eq!(a1, Report { id: "00000000000000a1".into(), app: KERNEL_APP, text: "MakepadOS crash: panic on boot 00000000000000a1\nrip 0xffffffff81000000\n".into() });
    assert_eq!(dir.report(&vm).map(|r| (r.app, r.text)), Some((VM_APP, "MakepadOS VM crash: guest reset (lease l1, run 7)\n".into())));
    for bad in ["../index", "index", "VM-1", "", "00000000000000c3"] {
        assert_eq!(dir.report(bad), None, "{bad:?}");
        assert!(dir.ack(bad).unwrap_err().starts_with("no crash report"), "{bad:?}");
    }
    dir.ack("00000000000000a1").unwrap();
    dir.ack(&vm).unwrap();
    assert_eq!(dir.pending(), ["00000000000000b2"]);
    assert!(dir.report("00000000000000a1").is_some(), "an acked report is still there to read");
    assert_eq!(scratch.dir().pending(), ["00000000000000b2"], "acks outlive the process");
    assert_eq!(scratch.kernel_files(), before, "nothing written in the kernel's directory");
    // the kernel's index moves on: the dropped report's marker goes with the next ack
    scratch.harvest(&["00000000000000b2", "00000000000000c3"]);
    dir.ack("00000000000000c3").unwrap();
    let mut markers: Vec<String> = fs::read_dir(scratch.0.join("cache/acked")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    markers.sort();
    assert_eq!(markers, ["00000000000000c3", "vm-1700000000000-0"]);
    assert_eq!(dir.pending(), ["00000000000000b2"]);
    let _ = CrashDir::system();
}

/// A guest's report is kept whole under its own id and never over another, and says first what
/// killed it, then where, the VMM's exit and its console's last bytes.
#[test]
fn a_vm_crash_report_is_persisted_whole_and_never_overwritten() {
    let scratch = Scratch::new("vm");
    let dir = scratch.dir();
    let console = b"[    0.1] booting\nKernel panic - not syncing: Attempted to kill init! \xff\n";
    let text = vm_report("lease l7", &[17, 18], "its agent stream closed while its lease held it", Some("vCPU 0: guest shutdown (power-off or triple fault), rip unknown"), console);
    assert_eq!(text, format!(
        "MakepadOS VM crash: vCPU 0: guest shutdown (power-off or triple fault), rip unknown (lease l7, run 17, 18)\n\
         its agent stream closed while its lease held it\n\
         VMM: vCPU 0: guest shutdown (power-off or triple fault), rip unknown\n\
         console: its last {} bytes\n\
         [    0.1] booting\nKernel panic - not syncing: Attempted to kill init! \u{fffd}\n", console.len()));
    let id = dir.save_vm("1700000000000-1", &text).unwrap();
    assert_eq!(fs::read_to_string(scratch.0.join(format!("cache/{id}.txt"))).unwrap(), text);
    assert!(!scratch.0.join(format!("cache/{id}.txt.new")).exists(), "listed only once whole");
    assert_eq!(dir.save_vm("1700000000000-1", "another").unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read_to_string(scratch.0.join(format!("cache/{id}.txt"))).unwrap(), text, "never over another");
    assert_eq!(dir.save_vm("../escape", "x").unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(dir.pending(), [id.clone()]);
    assert_eq!(dir.report(&id).unwrap().text, text);
    // a guest that never ran a command, with no exit of its own and a silent console
    let quiet = vm_report("lease l8", &[], "VM resume: ResumeAck timed out", None, b"no newline");
    assert_eq!(quiet, "MakepadOS VM crash: VM resume: ResumeAck timed out (lease l8, no run)\nVM resume: ResumeAck timed out\n\
        VMM: no exit of the guest's own (it ran until the host stopped it)\nconsole: its last 10 bytes\nno newline\n");
}

/// The console ring keeps exactly the last 64 KiB, however the guest's writes are cut, and its
/// reader drains the console until the VM closes it, then ends.
#[test]
fn the_console_tail_keeps_the_last_64_kib() {
    let mut ring = VecDeque::new();
    let all: Vec<u8> = (0..200_000u32).map(|n| (n % 251) as u8).collect();
    for chunk in all.chunks(7919) {
        keep(&mut ring, chunk);
        assert!(ring.len() <= CONSOLE_TAIL_BYTES);
    }
    assert_eq!(ring.iter().copied().collect::<Vec<u8>>(), all[all.len() - CONSOLE_TAIL_BYTES..]);
    let mut one = VecDeque::from(vec![1u8; 10]);
    keep(&mut one, &all);
    assert_eq!(one.iter().copied().collect::<Vec<u8>>(), all[all.len() - CONSOLE_TAIL_BYTES..], "one write past the bound keeps its own tail");
    let (console, output) = std::sync::mpsc::channel();
    let tail = ConsoleTail::follow(output).unwrap();
    console.send(b"booting\n".to_vec()).unwrap();
    for chunk in all.chunks(4096) {
        console.send(chunk.to_vec()).unwrap();
    }
    console.send(b"panic\n".to_vec()).unwrap();
    assert!(tail.snapshot().len() <= CONSOLE_TAIL_BYTES);
    drop(console);
    let kept = tail.finish();
    let mut want = all.clone();
    want.extend_from_slice(b"panic\n");
    assert_eq!(kept, want[want.len() - CONSOLE_TAIL_BYTES..], "all it wrote, to the last byte");
}
