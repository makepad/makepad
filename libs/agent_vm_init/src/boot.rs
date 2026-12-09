//! What PID 1 does before it serves the host: the guest's file systems, the
//! shared workspace and loopback. Linux only; nothing here runs on the host.
//!
//! A vsock host gets [`early_boot`]: everything, the workspace included. The
//! arm64 soft VM boots a template that must not have mounted the workspace
//! yet (Plan §4.2): [`early_boot_pre_mount`] leaves it out, and the host's
//! `MountWorkspace` mounts it later through [`mount_workspace`].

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

/// The guest's own file systems, before any workspace.
fn system_mounts(steps: &mut Vec<BootStep>) {
    mount_step(steps, "proc", "/proc", "proc", None);
    mount_step(steps, "sysfs", "/sys", "sysfs", None);
    mount_step(steps, "devtmpfs", "/dev", "devtmpfs", None);
    mount_step(steps, "devpts", "/dev/pts", "devpts", Some("ptmxmode=0666,mode=0620"));
    mount_step(steps, "tmpfs", "/tmp", "tmpfs", Some("mode=1777"));
    mount_step(steps, "tmpfs", "/run", "tmpfs", Some("mode=0755"));
}

fn loopback_step(steps: &mut Vec<BootStep>) {
    steps.push(BootStep { what: "configure lo 127.0.0.1/8".to_string(), result: sys::configure_loopback() });
}

/// Mounts `/proc`, `/sys`, `/dev`, `/dev/pts`, `/tmp`, `/run` and the
/// workspace, and brings up `lo`. Every step is tried; the caller decides
/// what a failed one means (only the workspace is essential).
pub fn early_boot() -> Vec<BootStep> {
    let mut steps = Vec::new();
    system_mounts(&mut steps);
    mount_step(&mut steps, WORKSPACE_TAG, WORKSPACE_DIR, "virtiofs", None);
    loopback_step(&mut steps);
    steps
}

/// [`early_boot`] without the workspace: what a soft VM template boots to,
/// so its snapshot holds no mounted workspace and no cached guest inodes.
pub fn early_boot_pre_mount() -> Vec<BootStep> {
    let mut steps = Vec::new();
    system_mounts(&mut steps);
    loopback_step(&mut steps);
    steps
}

/// Mounts the virtio-fs `tag` at the absolute `target` (created if
/// missing), read-only when asked: the host's `MountWorkspace`. When the
/// kernel says busy, it counts as mounted only if `/proc/mounts` shows this
/// very mount: `tag` on `target`, virtio-fs, read-only exactly as asked.
pub fn mount_workspace(tag: &str, target: &str, read_only: bool) -> io::Result<()> {
    let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidInput, what.to_string());
    if tag.is_empty() || tag.len() > 36 {
        // virtio-fs tags are at most 36 bytes.
        return Err(invalid("bad virtio-fs tag"));
    }
    let path = std::path::Path::new(target);
    if !path.is_absolute() || path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err(invalid("the mount target must be an absolute path without `..`"));
    }
    std::fs::create_dir_all(path)?;
    let flags = if read_only { sys::MS_RDONLY } else { 0 };
    match sys::mount_fs_with_flags(tag, target, "virtiofs", flags, None) {
        Err(err) if err.raw_os_error() == Some(16) => {
            let mounts = std::fs::read_to_string("/proc/mounts")?;
            if crate::boot_probe::shows_workspace_mount(&mounts, tag, target, read_only) {
                Ok(())
            } else {
                Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{target}: busy, and not with this mount")))
            }
        }
        other => other,
    }
}

/// Powers the guest off; PID 1 must never return.
pub fn power_off() -> io::Error {
    sys::power_off()
}
