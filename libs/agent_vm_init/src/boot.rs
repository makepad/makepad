//! What PID 1 does before it serves the host: the guest's file systems, the
//! shared workspace and loopback. Linux only; nothing here runs on the host.

use crate::sys;
use std::io;

/// The virtio-fs tag the host shares the workspace under.
pub const WORKSPACE_TAG: &str = "workspace";
/// Where the workspace is mounted in the guest.
pub const WORKSPACE_DIR: &str = "/workspace";

/// One step of the early boot and how it went.
#[derive(Debug)]
pub struct BootStep {
    pub what: String,
    pub result: io::Result<()>,
}

fn mount_step(steps: &mut Vec<BootStep>, source: &str, target: &str, fstype: &str, data: Option<&str>) {
    let result = std::fs::create_dir_all(target).and_then(|()| {
        match sys::mount_fs(source, target, fstype, data) {
            // Already mounted (an initramfs that mounted it, a second run).
            Err(err) if err.raw_os_error() == Some(16) => Ok(()),
            other => other,
        }
    });
    steps.push(BootStep { what: format!("mount {fstype} on {target}"), result });
}

/// Mounts `/proc`, `/sys`, `/dev`, `/dev/pts`, `/tmp`, `/run` and the
/// workspace, and brings up `lo`. Every step is tried; the caller decides
/// what a failed one means (only the workspace is essential).
pub fn early_boot() -> Vec<BootStep> {
    let mut steps = Vec::new();
    mount_step(&mut steps, "proc", "/proc", "proc", None);
    mount_step(&mut steps, "sysfs", "/sys", "sysfs", None);
    mount_step(&mut steps, "devtmpfs", "/dev", "devtmpfs", None);
    mount_step(&mut steps, "devpts", "/dev/pts", "devpts", Some("ptmxmode=0666,mode=0620"));
    mount_step(&mut steps, "tmpfs", "/tmp", "tmpfs", Some("mode=1777"));
    mount_step(&mut steps, "tmpfs", "/run", "tmpfs", Some("mode=0755"));
    mount_step(&mut steps, WORKSPACE_TAG, WORKSPACE_DIR, "virtiofs", None);
    steps.push(BootStep { what: "configure lo 127.0.0.1/8".to_string(), result: sys::configure_loopback() });
    steps
}

/// Powers the guest off; PID 1 must never return.
pub fn power_off() -> io::Error {
    sys::power_off()
}
